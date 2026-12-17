//! Retained tool artifacts and bounded selectors. Callers retain authorization and delivery policy.
#![deny(clippy::print_stdout, clippy::print_stderr)]
pub mod exact_reuse;
mod generated_images;
mod regex_candidates;
pub use generated_images::image_generation_artifact_path;
pub mod recovery;
pub mod source;
#[path = "raw_output_artifact_task.rs"]
pub mod capture;

#[path = "artifact_comparison.rs"]
pub mod comparison;

#[path = "line_mapping.rs"]
pub mod line_mapping;

#[path = "structured_extraction.rs"]
pub mod structured;
pub mod structured_query;

#[path = "retention_pressure.rs"]
pub mod pressure;

#[cfg(windows)]
#[path = "artifact_snapshot_cache.rs"]
mod immutable_snapshot_cache;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use crate::exact_reuse::ExactResultCache;
use crate::exact_reuse::ExactReuseKey;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_file_system::AtomicWriteLock;
use codex_file_system::acquire_atomic_write_lock;
use codex_file_system::write_bytes_atomically;
use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalJsonPointer;
use codex_tools::CanonicalToolResult;
use codex_tools::CanonicalToolResultKind;
use codex_tools::ToolProjectionSection;
use codex_utils_string::TokenCountEstimate;
use codex_utils_string::approx_token_count_exceeds;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use tokio::io::AsyncWriteExt;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const ARTIFACT_EXPIRED_MESSAGE: &str = "artifact handle could not be resolved in this thread. This does not establish execution, failure or absence of effects. Use available output or reconcile state with the owner; do not replay the producer for recovery.";
// A command's output writer holds its artifact until the process exits; a
// yielded poll does not release it.
const ARTIFACT_WRITING_MESSAGE: &str = "artifact is still being written; command logs become readable when capture finalizes, not merely on yield or exit. For a live command, resume it with manage_process/interact using its original session_id and incarnation; do not poll this artifact or rerun the producer. Other writes may still be pending";
const ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION: &str = "active-tool-history";
const ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES: &[u8] = b"KD4_ACTIVE_TOOL_HISTORY_ARTIFACT_V1\n";
const DURABLE_RECEIPT_PROTECTION_EXTENSION: &str = "durable-receipt";
const DURABLE_RECEIPT_PROTECTION_MARKER_BYTES: &[u8] = b"KD4_DURABLE_RECEIPT_ARTIFACT_V1\n";

#[derive(Clone, Copy)]
enum ArtifactProtection {
    ToolHistory,
    DurableReceipt,
}

impl ArtifactProtection {
    fn extension(self) -> &'static str {
        match self {
            Self::ToolHistory => ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION,
            Self::DurableReceipt => DURABLE_RECEIPT_PROTECTION_EXTENSION,
        }
    }

    fn marker_bytes(self) -> &'static [u8] {
        match self {
            Self::ToolHistory => ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES,
            Self::DurableReceipt => DURABLE_RECEIPT_PROTECTION_MARKER_BYTES,
        }
    }

    fn from_extension(extension: Option<&str>) -> Option<Self> {
        match extension? {
            ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION => Some(Self::ToolHistory),
            DURABLE_RECEIPT_PROTECTION_EXTENSION => Some(Self::DurableReceipt),
            _ => None,
        }
    }

    fn path(self, artifact_path: &Path) -> PathBuf {
        artifact_path.with_extension(self.extension())
    }

    fn label(self) -> &'static str {
        match self {
            Self::ToolHistory => "history",
            Self::DurableReceipt => "durable receipt",
        }
    }
}
pub(crate) const MAX_RAW_OUTPUT_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
const RAW_OUTPUT_WRITE_CHUNK_BYTES: usize = 2 * 1024 * 1024;
/// Per-command ceiling for a plain command log (user decision, 2026-11-15).
/// Below it every producer byte is kept; past it nothing is appended and the
/// omitted byte count is recorded as an explicit gap.
pub const MAX_COMMAND_LOG_BYTES: u64 = 1024 * 1024 * 1024;
const COMMAND_LOG_CEILING_RECOVERY_HINT: &str = "Bytes after the per-command log ceiling were not captured and cannot be recovered from this artifact. Read the retained prefix with read_tool_output. Do not repeat the same command to see later output; run a narrower one (filter, limit, or write to a file) only if it is read-only or safely repeatable.";
pub const LAZY_RAW_OUTPUT_ARTIFACT_THRESHOLD_BYTES: usize = 64 * 1024;
const STREAMING_ARTIFACT_BUFFER_BYTES: usize = 64 * 1024;
const MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD: u64 = 256 * 1024 * 1024;
// Both byte budgets apply to evictable cache bytes, like the artifact-count
// limits. Durable protected history must not exhaust admission for its own
// thread's recovery directory or for other resumable threads.
const MAX_RETAINED_ARTIFACT_BYTES_TOTAL: u64 = 2 * 1024 * 1024 * 1024;
const MAX_RETENTION_INDEX_ROOTS: usize = 4;
// Artifacts referenced by durable thread history stay protected, so a root
// holds far more records than the unprotected retention limit. Only evictable
// records are indexed and counted here; protected records are validated by
// every listing but never indexed, so durable history growth cannot push the
// root past this cap. Past it every commit falls back to full-root scans (~0.3s
// each on Windows at 11K records, far longer at 260K), holding the per-root
// commit permit; memory tracks actual records (~0.8 KB each).
const MAX_RETENTION_INDEX_RECORDS: usize = 262_144;
const RETENTION_RECONCILIATION_INTERVAL: u64 = 128;
const EXTERNAL_RETENTION_RECONCILIATION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5 * 60);
// A root that sits at its count limit asks for a near-limit rescan after almost
// every commit. Those rescans run in the background, at most this often.
const DEFERRED_RETENTION_RECONCILIATION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(30);
const MAX_UNFINISHED_DEFERRED_REBUILDS: u8 = 3;
// A commit phase at least this long is logged with its name, so a held tool
// result can be attributed to admission, the shared lock, or bookkeeping.
const SLOW_ARTIFACT_COMMIT_PHASE: std::time::Duration = std::time::Duration::from_millis(250);
// One hold of the shared retention lock evicts for about this long, and always
// at least one artifact. A root far over its limits (protections released in
// bulk, another process's writes) is brought under them by a background drain
// that takes the lock once per batch and rests in between; a commit, in any
// process, polls for the lock every 50 ms, so the rest must be longer than that.
const RETENTION_EVICTION_BATCH_TIME: std::time::Duration = std::time::Duration::from_millis(50);
const RETENTION_EVICTION_DRAIN_REST: std::time::Duration = std::time::Duration::from_millis(75);
const RETENTION_BYTE_GUARD_BAND: u64 = MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64;
pub const RECOVERY_AGGREGATE_TOKEN_CEILING: usize = 10_000;
const RECOVERY_FRAGMENT_TOKEN_CEILING: usize = 1_000;
pub const RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN: usize = 128;
const MAX_AUTOMATIC_SUBDIVISIONS: u64 = 64;
const MAX_AUTOMATIC_SUBDIVISION_BYTES: u64 = 64 * 1_024;
pub(crate) const ARTIFACT_SEARCH_DEFAULT_MAX_RESULTS: usize = 20;
pub const ARTIFACT_SEARCH_MAX_RESULTS: usize = 100;
pub const ARTIFACT_SEARCH_MAX_CONTEXT_LINES: usize = 20;
pub const ARTIFACT_SEARCH_MAX_QUERY_BYTES: usize = 1_024;
pub const ARTIFACT_REGEX_MAX_SEARCH_BYTES: usize = 1024 * 1024;
pub const ARTIFACT_TAIL_DEFAULT_LINES: usize = 200;
pub const ARTIFACT_TAIL_MAX_LINES: usize = 2_000;
pub const ARTIFACT_TAIL_DEFAULT_BYTES: usize = 16_384;
pub const ARTIFACT_TAIL_MAX_BYTES: usize = 1024 * 1024;
const ARTIFACT_REGEX_SIZE_LIMIT: usize = 1024 * 1024;
const LOGICAL_ARTIFACT_METADATA_VERSION: u8 = 1;


const LOGICAL_ARTIFACT_TRANSACTION_EXTENSION: &str = "transaction";
const LOGICAL_ARTIFACT_CREATE_TRANSACTION_BYTES: &[u8] =
    b"KD4_LOGICAL_ARTIFACT_CREATE_TRANSACTION_V1\n";
const LOGICAL_ARTIFACT_ATTACH_TRANSACTION_BYTES: &[u8] =
    b"KD4_LOGICAL_ARTIFACT_ATTACH_TRANSACTION_V1\n";
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolOutputSelector {
    Bytes {
        start: u64,
        end: u64,
    },
    Lines {
        start: usize,
        end: usize,
    },
    Tail {
        #[serde(default = "artifact_tail_default_lines")]
        lines: usize,
        #[serde(default = "artifact_tail_default_bytes")]
        max_bytes: usize,
    },
    Section {
        id: String,
    },
    JsonPointer {
        pointer: String,
    },
    Structured {
        format: structured::Format,
        #[serde(default)]
        fields: Vec<String>,
        #[serde(default)]
        filters: Vec<structured::Filter>,
        #[serde(default = "structured::default_start_row")]
        start_row: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_row: Option<usize>,
        #[serde(default = "structured::default_max_rows")]
        max_rows: usize,
        #[serde(default = "structured::default_malformed_rows")]
        malformed_rows: structured::MalformedRows,
        #[serde(default)]
        pointer: String,
    },
    Search {
        query: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        regex: bool,
        #[serde(default = "artifact_search_default_exact_count", skip_serializing_if = "artifact_search_has_default_count")]
        exact_match_count: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        enclosing: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        case_insensitive: bool,
        #[serde(default)]
        start_byte: u64,
        #[serde(default = "artifact_search_default_max_results")]
        max_results: usize,
        #[serde(default = "artifact_search_default_context_lines")]
        context_lines: usize,
    },
}

impl ToolOutputSelector {
    pub fn is_search(&self) -> bool {
        matches!(self, Self::Search { .. })
    }

    pub fn is_paged(&self) -> bool {
        matches!(self, Self::Search { .. } | Self::Structured { .. })
    }
}

const fn artifact_search_default_exact_count() -> bool {
    true
}

fn artifact_search_has_default_count(exact: &impl PartialEq<bool>) -> bool {
    *exact == artifact_search_default_exact_count()
}

const fn artifact_search_default_max_results() -> usize {
    ARTIFACT_SEARCH_DEFAULT_MAX_RESULTS
}

const fn artifact_tail_default_lines() -> usize {
    ARTIFACT_TAIL_DEFAULT_LINES
}

const fn artifact_tail_default_bytes() -> usize {
    ARTIFACT_TAIL_DEFAULT_BYTES
}

/// The extra lookbehind byte distinguishes a clipped first line from a line
/// boundary without scanning the prefix. Neither it nor the prefix is delivered.
pub(crate) fn tail_window_limit(
    selector: &ToolOutputSelector,
    source_budget: usize,
) -> Result<usize, &'static str> {
    let ToolOutputSelector::Tail { lines, max_bytes } = selector else {
        return Err("expected a tail selector");
    };
    if !(1..=ARTIFACT_TAIL_MAX_LINES).contains(lines)
        || !(1..=ARTIFACT_TAIL_MAX_BYTES).contains(max_bytes)
    {
        return Err("tail requires 1..2000 lines and 1..1048576 max_bytes");
    }
    Ok((*max_bytes).min(source_budget).saturating_add(1))
}

/// Select at most N LF-delimited lines from a bounded EOF window. A final LF
/// terminates its line, not an extra empty line; nonempty unterminated EOF counts
/// as one line. A byte cap may return a partial first line, including split UTF-8.
pub(crate) fn tail_selector_result(
    selector: ToolOutputSelector,
    window: &[u8],
    source_end: u64,
    source_budget: usize,
) -> ToolOutputSelectorResult {
    let limit = match tail_window_limit(&selector, source_budget) {
        Ok(limit) => limit,
        Err(message) => return invalid_selector_result(selector, message),
    };
    let ToolOutputSelector::Tail { lines, .. } = &selector else {
        unreachable!("validated tail selector");
    };
    if source_budget == 0 {
        return ToolOutputSelectorResult::state(selector, ToolOutputSelectorStatus::AggregateOmitted);
    }
    let window_start = source_end.saturating_sub(window.len() as u64);
    let mut start = window.len().saturating_sub(limit - 1);
    let mut boundaries = 0;
    for index in (start..window.len()).rev() {
        if window[index] == b'\n' && index + 1 != window.len() {
            boundaries += 1;
            if boundaries == *lines {
                start = index + 1;
                break;
            }
        }
    }
    let bytes = &window[start..];
    let source_start = window_start + start as u64;
    let first_line_partial = source_start > 0
        && start.checked_sub(1).and_then(|index| window.get(index)) != Some(&b'\n');
    let last_line_unterminated = bytes.last().is_some_and(|byte| *byte != b'\n');
    let lines_returned = bytes.iter().filter(|byte| **byte == b'\n').count()
        + usize::from(last_line_unterminated);
    let children = (source_start > 0).then_some(ToolOutputSelector::Bytes {
        start: 0,
        end: source_start,
    }).into_iter().collect();
    let value = serde_json::json!({
        "lines_returned": lines_returned,
        "first_line_partial": first_line_partial,
        "last_line_unterminated": last_line_unterminated,
        "requested_lines_complete": !first_line_partial && (lines_returned == *lines || source_start == 0),
        "window_bytes": window.len(),
    });
    let mut result = successful_exact_selector_result(
        selector, CanonicalByteRange::new(source_start, source_end), children, bytes,
    );
    result.value = Some(value);
    result
}

fn snapshot_tail_result(
    selector: &ToolOutputSelector,
    snapshot: &[u8],
    source_budget: usize,
) -> ToolOutputSelectorResult {
    match tail_window_limit(selector, source_budget) {
        Ok(limit) => tail_selector_result(
            selector.clone(), &snapshot[snapshot.len().saturating_sub(limit)..],
            snapshot.len() as u64, source_budget,
        ),
        Err(message) => invalid_selector_result(selector.clone(), message),
    }
}

const fn artifact_search_default_context_lines() -> usize {
    codex_command_analysis::shell_output_summary::FOCUS_CONTEXT_LINES
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputSelectorStatus {
    Ok,
    SelectorTooLarge,
    AggregateOmitted,
    NotFound,
    Invalid,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ByteSubdivisionPlan {
    pub range: CanonicalByteRange,
    pub chunk_bytes: u64,
    pub chunk_count: u64,
    pub selector_kind: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolOutputSelectorResult {
    pub selector: ToolOutputSelector,
    pub status: ToolOutputSelectorStatus,
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_range: Option<CanonicalByteRange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subdivision_plan: Option<ByteSubdivisionPlan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_selectors: Vec<ToolOutputSelector>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation: Option<ToolOutputSelector>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl ToolOutputSelectorResult {
    fn state(selector: ToolOutputSelector, status: ToolOutputSelectorStatus) -> Self {
        let continuation =
            (status == ToolOutputSelectorStatus::AggregateOmitted).then(|| selector.clone());
        Self {
            selector,
            status,
            complete: false,
            exact_bytes: None,
            canonical_range: None,
            text: None,
            value: None,
            data_base64: None,
            subdivision_plan: None,
            child_selectors: Vec::new(),
            continuation,
            message: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ReadToolOutputResult {
    pub artifact_id: String,
    pub canonical_sha256: String,
    pub canonical_bytes: u64,
    pub retained_bytes: u64,
    // Known complete producer capture, not merely all bytes in the retained log.
    #[serde(default, rename = "retained_artifact_complete")]
    pub capture_complete: bool,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_ranges: Vec<CanonicalByteRange>,
    pub results: Vec<ToolOutputSelectorResult>,
}

impl ReadToolOutputResult {
    /// Requested-page delivery, independent of transport and whole-file coverage.
    pub fn selection_status(&self) -> &'static str {
        if self.complete
            && !self.results.is_empty()
            && self
                .results
                .iter()
                .all(|result| result.status == ToolOutputSelectorStatus::Ok && result.complete)
        {
            "complete"
        } else if self
            .results
            .iter()
            .any(|result| result.status == ToolOutputSelectorStatus::Ok)
        {
            "partial"
        } else {
            "failed"
        }
    }

    /// Exact bytes delivered in this response, including hydrated search context.
    /// Coordinates, recovery handles, and shared references alone are not delivery.
    pub fn delivered_ranges(&self) -> Vec<(u64, u64)> {
        self.payload_ranges(false)
    }

    /// Budget semantic values by their lexical source extent without claiming
    /// that their original spelling was delivered. Reconstruction and overlapping
    /// selectors must neither erase nor double-charge represented source bytes.
    pub fn represented_source_bytes(&self) -> u64 {
        self.payload_ranges(true)
            .iter()
            .map(|(start, end)| end - start)
            .sum()
    }

    fn payload_ranges(&self, include_semantic: bool) -> Vec<(u64, u64)> {
        let mut ranges = Vec::new();
        for result in &self.results {
            if result.status != ToolOutputSelectorStatus::Ok {
                continue;
            }
            if let Some(range) = result.canonical_range
                && (result.text.is_some()
                    || result.data_base64.is_some()
                    || (include_semantic && !result.selector.is_search() && result.value.is_some()))
            {
                ranges.push((range.start, range.end));
            }
            if result.selector.is_search()
                && let Some(hydrated) = result
                    .value
                    .as_ref()
                    .and_then(|value| value["hydrated_ranges"].as_array())
            {
                for value in hydrated {
                    if (value["text"].is_string() || value["data_base64"].is_string())
                        && let (Some(start), Some(end)) = (
                            value["canonical_range"]["start"].as_u64(),
                            value["canonical_range"]["end"].as_u64(),
                        )
                        && start <= end
                        && end <= self.canonical_bytes
                    {
                        ranges.push((start, end));
                    }
                }
            }
        }
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        merged
    }

    /// Evidence describes delivered coverage, never requested or merely retained bytes.
    /// Equivalent line/byte selectors and overlapping ranges have the same identity.
    pub fn delivered_evidence(&self) -> Option<Value> {
        let ranges = self.delivered_ranges();
        let mut values = Vec::new();
        for result in &self.results {
            if result.status != ToolOutputSelectorStatus::Ok {
                continue;
            }
            if result.canonical_range.is_some()
                && (result.text.is_some() || result.data_base64.is_some())
            {
                continue;
            }
            if let Some(value) = &result.value {
                // Search values include the query and scanned coverage, including
                // successful negative searches. JSON selections retain their location.
                if let ToolOutputSelector::Search {
                    query,
                    regex,
                    case_insensitive,
                    start_byte,
                    ..
                } = &result.selector
                {
                    let proof = value.as_object().map_or_else(|| value.clone(), |fields| {
                        Value::Object(fields.iter()
                            .filter(|(key, _)| key.as_str() != "hydrated_ranges")
                            .map(|(key, value)| (key.clone(), value.clone())).collect())
                    });
                    values.push(serde_json::json!({
                        "matching": {"query": query, "regex": regex, "case_insensitive": case_insensitive, "start_byte": start_byte},
                        "value": proof,
                    }));
                } else {
                    values.push(serde_json::json!({
                        "selector": result.selector,
                        "value": value,
                    }));
                }
            }
        }
        if ranges.is_empty() && values.is_empty() {
            return None;
        }
        values.sort_by_cached_key(Value::to_string);
        values.dedup();
        Some(serde_json::json!({
            "sha256": self.canonical_sha256,
            "ranges": ranges,
            "values": values,
        }))
    }
}

impl Serialize for ReadToolOutputResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut result = serializer.serialize_struct("ReadToolOutputResult", 10)?;
        result.serialize_field("artifact_id", &self.artifact_id)?;
        result.serialize_field("canonical_sha256", &self.canonical_sha256)?;
        result.serialize_field("canonical_bytes", &self.canonical_bytes)?;
        result.serialize_field("retained_bytes", &self.retained_bytes)?;
        // `complete` remains the legacy selection-completeness field.
        result.serialize_field("complete", &self.complete)?;
        result.serialize_field("selection_status", &self.selection_status())?;
        result.serialize_field("delivered_selection_complete", &self.complete)?;
        result.serialize_field(
            "retained_artifact_complete",
            &(self.capture_complete
                && self.retained_bytes == self.canonical_bytes
                && self.unavailable_ranges.is_empty()),
        )?;
        if !self.unavailable_ranges.is_empty() {
            result.serialize_field("unavailable_ranges", &self.unavailable_ranges)?;
        }
        result.serialize_field("results", &self.results)?;
        result.end()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct LogicalArtifactSegment {
    index: u32,
    range: CanonicalByteRange,
}

fn known_capture_complete() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct LogicalArtifactMetadata {
    version: u8,
    artifact_id: String,
    canonical_kind: CanonicalToolResultKind,
    canonical_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retained_sha256: Option<String>,
    canonical_bytes: u64,
    retained_bytes: u64,
    // Persisted logical metadata authenticates canonical completeness; a raw
    // log without it cannot establish whether producer output was lost.
    #[serde(default = "known_capture_complete")]
    capture_complete: bool,
    complete: bool,
    unavailable_ranges: Vec<CanonicalByteRange>,
    json_pointers: CanonicalJsonIndex,
    sections: Vec<ToolProjectionSection>,
    line_starts: Vec<u64>,
    segments: Vec<LogicalArtifactSegment>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CanonicalOutputArtifact {
    pub id: Option<ToolOutputArtifactId>,
    pub retained_bytes: u64,
    pub complete: bool,
    pub unavailable_ranges: Vec<CanonicalByteRange>,
    pub error: Option<String>,
}

impl CanonicalOutputArtifact {
    pub fn artifact_id(&self) -> Option<String> {
        self.id.map(|id| id.to_string())
    }
}




#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetentionModeKind {
    Indexed,
    Dirty,
    Reconciling,
    ScanOnly,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetentionDeltaDisposition {
    ApplyIndexed,
    IgnoreScanOnly,
    RejectCurrent,
    RejectStale,
}

#[derive(Debug, Clone)]
struct ArtifactRetentionRecord {
    path: PathBuf,
    thread_directory: PathBuf,
    bytes: u64,
    modified: SystemTime,
    protected: bool,
}

#[derive(Debug, Clone, Default)]
struct ThreadRetentionIndex {
    artifacts: usize,
    unprotected_paths: BTreeSet<PathBuf>,
    bytes: u64,
    unprotected_bytes: u64,
    unprotected: usize,
}

impl ThreadRetentionIndex {
    fn is_near_limit(&self) -> bool {
        self.unprotected >= max_retained_artifacts_per_thread().saturating_sub(1)
            || self.unprotected_bytes >= MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
                .saturating_sub(RETENTION_BYTE_GUARD_BAND)
    }
}

#[derive(Debug, Clone, Default)]
struct RetentionIndex {
    records: BTreeMap<PathBuf, ArtifactRetentionRecord>,
    threads: BTreeMap<PathBuf, ThreadRetentionIndex>,
    global_order: BTreeSet<(SystemTime, PathBuf)>,
    total_bytes: u64,
    unprotected_bytes: u64,
    unprotected: usize,
    near_limit_threads: usize,
    logical_mutations_since_reconciliation: u64,
    near_limit_reconciled: bool,
    near_limit_pending: bool,
    background_reconciliation_pending: bool,
}

impl RetentionIndex {
    // Callers normalize keys before taking the registry mutex. Index operations
    // must not resolve filesystem paths while that shared mutex is held.
    fn insert(&mut self, record: ArtifactRetentionRecord) -> bool {
        self.remove(&record.path);
        // Protected history is never evicted and charges no budget, so it is not
        // indexed: its growth must not exhaust the bounded index and push every
        // commit into full-root scans. Clearing a marker publishes the record again.
        if record.protected {
            return true;
        }
        let Some(thread_bytes) = self
            .threads
            .get(&record.thread_directory)
            .map_or(Some(record.bytes), |thread| {
                thread.bytes.checked_add(record.bytes)
            })
        else {
            return false;
        };
        let Some(total_bytes) = self.total_bytes.checked_add(record.bytes) else {
            return false;
        };
        let thread = self
            .threads
            .entry(record.thread_directory.clone())
            .or_default();
        let was_near = thread.is_near_limit();
        thread.artifacts = thread.artifacts.saturating_add(1);
        thread.bytes = thread_bytes;
        if !record.protected {
            thread.unprotected_paths.insert(record.path.clone());
            thread.unprotected_bytes += record.bytes;
            thread.unprotected = thread.unprotected.saturating_add(1);
            self.unprotected = self.unprotected.saturating_add(1);
            // Bounded by the checked total_bytes above.
            self.unprotected_bytes += record.bytes;
        }
        self.near_limit_threads += usize::from(!was_near && thread.is_near_limit());
        self.total_bytes = total_bytes;
        if !record.protected {
            self.global_order.insert((record.modified, record.path.clone()));
        }
        self.records.insert(record.path.clone(), record);
        true
    }

    fn remove(&mut self, path: &Path) -> Option<ArtifactRetentionRecord> {
        let record = self.records.remove(path)?;
        self.global_order
            .remove(&(record.modified, record.path.clone()));
        self.total_bytes = self.total_bytes.saturating_sub(record.bytes);
        if !record.protected {
            self.unprotected = self.unprotected.saturating_sub(1);
            self.unprotected_bytes = self.unprotected_bytes.saturating_sub(record.bytes);
        }
        let remove_thread = if let Some(thread) = self.threads.get_mut(&record.thread_directory) {
            let was_near = thread.is_near_limit();
            thread.artifacts = thread.artifacts.saturating_sub(1);
            thread.unprotected_paths.remove(path);
            thread.bytes = thread.bytes.saturating_sub(record.bytes);
            if !record.protected {
                thread.unprotected_bytes = thread.unprotected_bytes.saturating_sub(record.bytes);
                thread.unprotected = thread.unprotected.saturating_sub(1);
            }
            self.near_limit_threads -= usize::from(was_near && !thread.is_near_limit());
            thread.artifacts == 0
        } else {
            false
        };
        if remove_thread {
            self.threads.remove(&record.thread_directory);
        }
        Some(record)
    }

    fn thread_cache_totals(&self, directory: &Path) -> (u64, usize) {
        self.threads.get(directory).map_or((0, 0), |thread| {
            (thread.unprotected_bytes, thread.unprotected)
        })
    }

    fn is_near_limit(&self) -> bool {
        let global_near = self.unprotected >= max_retained_artifacts_total().saturating_sub(1)
            || self.unprotected_bytes
                >= MAX_RETAINED_ARTIFACT_BYTES_TOTAL.saturating_sub(RETENTION_BYTE_GUARD_BAND);
        global_near || self.near_limit_threads != 0
    }

    fn note_logical_mutation(&mut self) {
        self.logical_mutations_since_reconciliation = self
            .logical_mutations_since_reconciliation
            .saturating_add(1);
    }
}

#[derive(Debug)]
enum RetentionRootMode {
    Indexed(RetentionIndex),
    Dirty,
    Reconciling { invalidated: bool },
    ScanOnly { operations_since_probe: u64 },
}

#[derive(Debug)]
struct RetentionRootState {
    generation: u64,
    mode: RetentionRootMode,
    last_access: u64,
    /// When this process last scheduled a rescan for other processes' writes.
    /// Kept outside the index, which each rescan replaces.
    last_external_reconciliation: Option<std::time::Instant>,
    /// When a commit last handed a forced or near-limit rescan of a usable
    /// index to the background refresh instead of running it inline.
    last_deferred_reconciliation: Option<std::time::Instant>,
    /// Index rebuilds handed to the background refresh that have not finished.
    /// At the bound the next rebuild runs inline, so a root that keeps being
    /// invalidated, or cannot be indexed, still gets a complete scan.
    unfinished_deferred_rebuilds: u8,
}

#[derive(Debug, Default)]
struct RetentionRegistry {
    roots: BTreeMap<PathBuf, RetentionRootState>,
    access_clock: u64,
    pending_sync: BTreeMap<PathBuf, BTreeMap<PathBuf, u64>>,
    next_sync: u64,
    evictions: std::collections::VecDeque<pressure::EvictionReceipt>,
}

#[derive(Debug, Clone)]
struct RetentionIndexToken {
    root: PathBuf,
    generation: Option<u64>,
    starting_mode: RetentionModeKind,
}

#[derive(Debug)]
enum InactiveRemovalOutcome {
    RemovedOrAbsent,
    Active,
    Ambiguous(std::io::Error),
}

#[derive(Debug)]
enum RetentionScanCandidate {
    Indexed(RetentionIndex),
    Oversized,
}

#[derive(Debug, Clone, Copy, Default)]
struct RetentionUsage {
    thread_bytes: u64,
    global_bytes: u64,
}

/// Bounds one hold of the shared retention lock by an eviction pass. The first
/// eviction is always allowed, so every pass makes progress. When a pass stops
/// with a limit still exceeded it records which one; the remainder belongs to
/// the background drain, never to the commit that happened to find it.
struct EvictionBudget {
    started: std::time::Instant,
    limit: std::time::Duration,
    attempted: usize,
    removed: usize,
    thread_backlog: bool,
    global_backlog: bool,
    family_inventory: EvictionFamilyInventory,
}

impl EvictionBudget {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            limit: RETENTION_EVICTION_BATCH_TIME,
            attempted: 0,
            removed: 0,
            thread_backlog: false,
            global_backlog: false,
            family_inventory: EvictionFamilyInventory::default(),
        }
    }

    /// A scan lists the root before it can evict, so the listing's cost buys an
    /// equally long eviction. Otherwise a root of N candidates would be scanned
    /// N times to evict N artifacts.
    fn listed(&mut self) {
        self.limit = self.limit.max(self.started.elapsed());
        self.started = std::time::Instant::now();
    }

    fn spent(&self) -> bool {
        self.attempted > 0 && self.started.elapsed() >= self.limit
    }

    fn backlog(&self) -> bool {
        self.thread_backlog || self.global_backlog
    }
}

pub(crate) fn max_retained_artifacts_per_thread() -> usize {
    128
}

/// The 2 GiB byte limit bounds disk use; at the ~195 KiB mean unprotected
/// artifact this count binds near 1.5 GiB. At 1,024 a shared root sat at the
/// count limit, so every commit evicted and near-limit rescans recurred.
fn max_retained_artifacts_total() -> usize {
    8_192
}

fn retention_registry() -> &'static StdMutex<RetentionRegistry> {
    static RETENTION_REGISTRY: OnceLock<StdMutex<RetentionRegistry>> = OnceLock::new();
    RETENTION_REGISTRY.get_or_init(|| StdMutex::new(RetentionRegistry::default()))
}

fn lock_retention_registry() -> std::sync::MutexGuard<'static, RetentionRegistry> {
    retention_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// Capability publication and lookup should not share the index/eviction
// lock. The pending-to-failed transition still has one authority.
#[derive(Default)]
struct CanonicalRetentionRegistry {
    pending_canonical: BTreeMap<PathBuf, CanonicalRetentionOwners>,
    failed_canonical: BTreeMap<PathBuf, String>,
}

struct CanonicalRetentionOwners {
    newest: uuid::Uuid,
    in_flight: usize,
}

fn lock_canonical_retention_registry() -> std::sync::MutexGuard<'static, CanonicalRetentionRegistry> {
    static REGISTRY: OnceLock<StdMutex<CanonicalRetentionRegistry>> = OnceLock::new();
    REGISTRY
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn indexing_disabled() -> &'static AtomicBool {
    static DISABLED: AtomicBool = AtomicBool::new(false);
    &DISABLED
}

fn next_index_generation() -> Option<u64> {
    static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
    if indexing_disabled().load(Ordering::Acquire) {
        return None;
    }
    match NEXT_GENERATION.try_update(Ordering::AcqRel, Ordering::Acquire, |generation| {
        generation.checked_add(1)
    }) {
        Ok(generation) => Some(generation),
        Err(_) => {
            indexing_disabled().store(true, Ordering::Release);
            None
        }
    }
}

fn normalized_tool_output_root(root: &Path) -> PathBuf {
    normalized_retention_path(root)
}

fn normalized_retention_path(path: &Path) -> PathBuf {
    if let Ok(path) = dunce::canonicalize(path) {
        return path;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = dunce::canonicalize(parent)
    {
        return parent.join(name);
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn tool_output_root_for_directory(directory: &Path) -> PathBuf {
    normalized_tool_output_root(directory.parent().unwrap_or_else(|| Path::new(".")))
}

fn root_mode_kind(mode: &RetentionRootMode) -> RetentionModeKind {
    match mode {
        RetentionRootMode::Indexed(_) => RetentionModeKind::Indexed,
        RetentionRootMode::Dirty => RetentionModeKind::Dirty,
        RetentionRootMode::Reconciling { .. } => RetentionModeKind::Reconciling,
        RetentionRootMode::ScanOnly { .. } => RetentionModeKind::ScanOnly,
    }
}

fn evict_registry_root_if_needed(registry: &mut RetentionRegistry, keep_root: &Path) {
    if registry.roots.len() < MAX_RETENTION_INDEX_ROOTS || registry.roots.contains_key(keep_root) {
        return;
    }
    let oldest = registry
        .roots
        .iter()
        .min_by_key(|(_, state)| state.last_access)
        .map(|(root, _)| root.clone());
    if let Some(oldest) = oldest {
        registry.roots.remove(&oldest);
    }
}

fn insert_dirty_root(registry: &mut RetentionRegistry, root: PathBuf) -> Option<u64> {
    let generation = next_index_generation()?;
    evict_registry_root_if_needed(registry, &root);
    registry.access_clock = registry.access_clock.saturating_add(1);
    registry.roots.insert(
        root,
        RetentionRootState {
            generation,
            mode: RetentionRootMode::Dirty,
            last_access: registry.access_clock,
            last_external_reconciliation: None,
            last_deferred_reconciliation: None,
            unfinished_deferred_rebuilds: 0,
        },
    );
    Some(generation)
}

fn capture_retention_token(directory: &Path) -> RetentionIndexToken {
    let root = tool_output_root_for_directory(directory);
    if indexing_disabled().load(Ordering::Acquire) {
        return RetentionIndexToken {
            root,
            generation: None,
            starting_mode: RetentionModeKind::Disabled,
        };
    }
    let mut registry = lock_retention_registry();
    registry.access_clock = registry.access_clock.saturating_add(1);
    let access = registry.access_clock;
    if let Some(state) = registry.roots.get_mut(&root) {
        state.last_access = access;
        return RetentionIndexToken {
            root,
            generation: Some(state.generation),
            starting_mode: root_mode_kind(&state.mode),
        };
    }
    let generation = insert_dirty_root(&mut registry, root.clone());
    RetentionIndexToken {
        root,
        generation,
        starting_mode: if generation.is_some() {
            RetentionModeKind::Dirty
        } else {
            RetentionModeKind::Disabled
        },
    }
}

async fn capture_retention_token_async(directory: &Path) -> std::io::Result<RetentionIndexToken> {
    let directory = directory.to_path_buf();
    run_blocking_artifact_io(move || Ok(capture_retention_token(&directory))).await
}

fn transition_current_root_to_dirty(registry: &mut RetentionRegistry, root: &Path) {
    let Some(state) = registry.roots.get_mut(root) else {
        let _ = insert_dirty_root(registry, root.to_path_buf());
        return;
    };
    match &mut state.mode {
        RetentionRootMode::Dirty => {
            if let Some(generation) = next_index_generation() {
                state.generation = generation;
            }
        }
        RetentionRootMode::Reconciling { invalidated } => {
            *invalidated = true;
        }
        RetentionRootMode::ScanOnly { .. } => {
            let Some(generation) = next_index_generation() else {
                indexing_disabled().store(true, Ordering::Release);
                return;
            };
            state.generation = generation;
            state.mode = RetentionRootMode::Dirty;
        }
        RetentionRootMode::Indexed(_) => {
            let Some(generation) = next_index_generation() else {
                indexing_disabled().store(true, Ordering::Release);
                return;
            };
            state.generation = generation;
            state.mode = RetentionRootMode::Dirty;
        }
    }
}

fn retention_delta_disposition(
    token: &RetentionIndexToken,
    state: &RetentionRootState,
) -> RetentionDeltaDisposition {
    if token.generation != Some(state.generation) {
        return RetentionDeltaDisposition::RejectStale;
    }
    match (token.starting_mode, root_mode_kind(&state.mode)) {
        (RetentionModeKind::Indexed, RetentionModeKind::Indexed) => {
            RetentionDeltaDisposition::ApplyIndexed
        }
        (RetentionModeKind::ScanOnly, RetentionModeKind::ScanOnly) => {
            RetentionDeltaDisposition::IgnoreScanOnly
        }
        _ => RetentionDeltaDisposition::RejectCurrent,
    }
}

fn reject_stale_delta(token: &RetentionIndexToken) {
    debug_assert_eq!(
        token.generation.is_none(),
        token.starting_mode == RetentionModeKind::Disabled
    );
    if token.generation.is_none() {
        return;
    }
    let mut registry = lock_retention_registry();
    transition_current_root_to_dirty(&mut registry, &token.root);
}

fn open_protection_marker(marker: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    configure_no_follow_open(&mut options);
    options.open(marker)
}

fn protection_marker_matches(mut file: File, expected: &[u8]) -> std::io::Result<bool> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata_is_reparse_point(&metadata)
        || metadata.len() != expected.len() as u64
    {
        return Ok(false);
    }
    // A short read ending normally is invalid content, not an I/O error.
    let mut bytes = Vec::with_capacity(expected.len());
    (&mut file)
        .take(expected.len() as u64)
        .read_to_end(&mut bytes)?;
    if bytes != expected {
        return Ok(false);
    }
    let mut trailing = [0_u8; 1];
    match file.read(&mut trailing) {
        Ok(0) => Ok(true),
        Ok(_) => Ok(false),
        Err(err) => Err(err),
    }
}

fn retention_protection_marker_status(marker: &Path, expected: &[u8]) -> std::io::Result<bool> {
    let matches = match open_protection_marker(marker) {
        Ok(file) => protection_marker_matches(file, expected)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    if matches {
        return Ok(true);
    }
    match std::fs::symlink_metadata(marker) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid retention protection marker `{}`", marker.display()),
        )),
        Err(err) => Err(err),
    }
}


fn artifact_retention_record_blocking(
    path: &Path,
) -> std::io::Result<Option<ArtifactRetentionRecord>> {
    let bytes = logical_artifact_disk_bytes(path)?;
    artifact_retention_record_with_bytes_blocking(path, bytes)
}

fn artifact_retention_record_with_bytes_blocking(
    path: &Path,
    bytes: u64,
) -> std::io::Result<Option<ArtifactRetentionRecord>> {
    let link_metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if link_metadata.file_type().is_symlink() || metadata_is_reparse_point(&link_metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path is a link or reparse point",
        ));
    }
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !metadata.is_file() || metadata_is_reparse_point(&metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path is not a regular file",
        ));
    }
    let protected = artifact_is_protected_blocking(path)?;
    let final_link_metadata = std::fs::symlink_metadata(path)?;
    if final_link_metadata.file_type().is_symlink()
        || metadata_is_reparse_point(&final_link_metadata)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path changed to a link or reparse point during retention observation",
        ));
    }
    let final_metadata = std::fs::metadata(path)?;
    if final_metadata.len() != metadata.len()
        || final_metadata.modified()? != metadata.modified()?
        || !final_metadata.is_file()
        || metadata_is_reparse_point(&final_metadata)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact metadata changed during retention observation",
        ));
    }
    let path = normalized_retention_path(path);
    Ok(Some(ArtifactRetentionRecord {
        path: path.clone(),
        thread_directory: path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
        bytes,
        modified: metadata.modified()?,
        protected,
    }))
}

/// Retention record from directory-listing metadata. Reconciliation discards
/// a scan that raced an internal mutation, so the scan needs no per-file reopen.
fn listed_retention_record(
    path: &Path,
    bytes: u64,
    metadata: &std::fs::Metadata,
    marker: Option<&(PathBuf, std::fs::Metadata)>,
) -> std::io::Result<ArtifactRetentionRecord> {
    if metadata.file_type().is_symlink() || metadata_is_reparse_point(metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path is a link or reparse point",
        ));
    }
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path is not a regular file",
        ));
    }
    let protected = match marker {
        None => false,
        Some((marker_path, marker))
            if marker.is_file()
                && !metadata_is_reparse_point(marker)
                && ArtifactProtection::from_extension(
                    marker_path.extension().and_then(|extension| extension.to_str()),
                ).is_some_and(|protection| marker.len() == protection.marker_bytes().len() as u64) =>
        {
            true
        }
        Some((marker_path, _)) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "invalid retention protection marker `{}`",
                    marker_path.display()
                ),
            ));
        }
    };
    // The scan root is normalized and listing names are exact, so the joined
    // path is already normalized; canonicalizing would reopen every artifact.
    let path = path.to_path_buf();
    Ok(ArtifactRetentionRecord {
        thread_directory: path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
        path,
        bytes,
        modified: metadata.modified()?,
        protected,
    })
}

fn logical_artifact_stem(name: &str) -> Option<&str> {
    if let Some(stem) = name.strip_suffix(".log") {
        return Some(stem);
    }
    if let Some(stem) = name.strip_suffix(".meta.json") {
        return Some(stem);
    }
    let (stem, segment) = name.rsplit_once(".segment-")?;
    (!stem.is_empty() && !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(stem)
}

/// One thread directory's retention records, read from its listing.
struct ThreadRetentionListing {
    records: Vec<ArtifactRetentionRecord>,
    /// Artifacts whose transaction markers were listed.
    transactions: Vec<PathBuf>,
    /// Evictable records when collected; otherwise every listed log.
    candidates: u64,
    /// More evictable records were listed than the record budget allowed.
    over_budget: bool,
}

/// Lists one thread directory. Listing metadata carries size, times, and link
/// attributes, so this opens no files; per-artifact opens took ~6 s at 14.5K
/// records. With a `record_budget`, every family's marker is validated but only
/// evictable (unprotected) records are returned and charged to that budget.
/// The transaction budget retains only the prefix the caller can use.
/// Listings can run without the shared lock, so an entry may
/// vanish mid-listing. Returns `None` when the directory no longer exists.
fn list_thread_retention_directory_blocking(
    directory: &Path,
    record_budget: Option<usize>,
    transaction_budget: usize,
) -> std::io::Result<Option<ThreadRetentionListing>> {
    let mut entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut listing = ThreadRetentionListing {
        records: Vec::new(),
        transactions: Vec::new(),
        candidates: 0,
        over_budget: false,
    };
    // Keep the no-per-file-open listing path for ordinary directories. If
    // protected history dwarfs the index capacity, finish discovery without
    // retaining families and stream a bounded record set in a second pass.
    let family_budget = record_budget.map(|budget| budget.saturating_mul(2).clamp(4096, 16384));
    let mut overflowed = false;
    let mut artifacts_by_stem =
        std::collections::HashMap::<String, (u64, Option<(PathBuf, std::fs::Metadata)>)>::new();
    let mut markers = std::collections::HashMap::<String, (PathBuf, std::fs::Metadata)>::new();
    let mut has_staging_entries = false;
    while let Some(entry) = entries.next().transpose()? {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        has_staging_entries |= name.starts_with('.');
        let extension = path.extension().and_then(|extension| extension.to_str());
        if extension == Some(LOGICAL_ARTIFACT_TRANSACTION_EXTENSION) {
            if listing.transactions.len() < transaction_budget {
                listing.transactions.push(path.with_extension("log"));
            }
            continue;
        }
        let is_log = extension == Some("log");
        if is_log {
            listing.candidates = listing.candidates.saturating_add(1);
        }
        if family_budget.is_none() || overflowed {
            continue;
        }
        let marker_stem = ArtifactProtection::from_extension(extension)
            .and_then(|protection| name.strip_suffix(protection.extension()))
            .and_then(|name| name.strip_suffix('.'));
        let Some(stem) = marker_stem.or_else(|| logical_artifact_stem(name)) else {
            continue;
        };
        let new_stem = if marker_stem.is_some() {
            !markers.contains_key(stem)
        } else {
            !artifacts_by_stem.contains_key(stem)
        };
        if new_stem
            && artifacts_by_stem.len().saturating_add(markers.len()) >= family_budget.unwrap_or(0)
        {
            overflowed = true;
            artifacts_by_stem.clear();
            markers.clear();
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if marker_stem.is_some() {
            markers.insert(stem.to_string(), (path, metadata));
            continue;
        }
        let bytes = metadata.len();
        let (entry_bytes, log_path) = if let Some(entry) = artifacts_by_stem.get_mut(stem) {
            entry
        } else {
            artifacts_by_stem.entry(stem.to_string()).or_default()
        };
        *entry_bytes = entry_bytes.checked_add(bytes).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "logical artifact byte total overflowed",
            )
        })?;
        if is_log {
            *log_path = Some((path, metadata));
        }
    }
    // Ordinary immutable families have no hidden staging files. Reuse this
    // listing to avoid two more full directory walks and a residency-lock
    // open for every inactive thread on a fresh process's first admission.
    // Staging cleanup touches only private pending files, not the committed
    // log/sidecar families collected above; its ownership locks stay intact.
    if has_staging_entries {
        recover_abandoned_stages(directory);
    }
    if let Some(record_budget) = record_budget {
        listing.candidates = 0;
        if overflowed {
            collect_bounded_thread_retention_records(directory, record_budget, &mut listing)?;
            return Ok(Some(listing));
        }
        for (stem, (bytes, log)) in artifacts_by_stem {
            let Some((path, metadata)) = log else {
                continue;
            };
            let record = listed_retention_record(&path, bytes, &metadata, markers.get(&stem))?;
            if record.protected {
                continue;
            }
            listing.candidates = listing.candidates.saturating_add(1);
            push_thread_retention_record(&mut listing, record_budget, record);
        }
    }
    Ok(Some(listing))
}

/// Second pass for unusually wide listings. Keep no state for protected
/// families, and sum sidecars and segments only for selected evictable logs.
fn collect_bounded_thread_retention_records(
    directory: &Path,
    record_budget: usize,
    listing: &mut ThreadRetentionListing,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "log")
            || path.file_name().and_then(|name| name.to_str()).is_none()
        {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut record = listed_retention_record(&path, 0, &metadata, None)?;
        for protection in [ArtifactProtection::ToolHistory, ArtifactProtection::DurableReceipt] {
            let marker = path.with_extension(protection.extension());
            match std::fs::symlink_metadata(&marker) {
                Ok(marker_metadata) => {
                    record = listed_retention_record(&path, 0, &metadata, Some(&(marker, marker_metadata)))?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if !record.protected {
            listing.candidates = listing.candidates.saturating_add(1);
            push_thread_retention_record(listing, record_budget, record);
        }
    }
    if listing.records.is_empty() {
        return Ok(());
    }
    let mut sizes = BTreeMap::new();
    for record in &listing.records {
        sizes.insert(record.path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default(), 0_u64);
    }
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(logical_artifact_stem) else { continue };
        let Some(bytes) = sizes.get_mut(stem) else { continue };
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        *bytes = bytes.checked_add(metadata.len()).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "logical artifact byte total overflowed")
        })?;
    }
    let observed_sizes = listing.records.iter().map(|record| {
        record.path.file_stem().and_then(|stem| stem.to_str())
            .and_then(|stem| sizes.get(stem)).copied().unwrap_or(0)
    }).collect::<Vec<_>>();
    drop(sizes);
    for (record, bytes) in listing.records.iter_mut().zip(observed_sizes) {
        record.bytes = bytes;
    }
    Ok(())
}

fn push_thread_retention_record(
    listing: &mut ThreadRetentionListing,
    record_budget: usize,
    record: ArtifactRetentionRecord,
) {
    if listing.over_budget {
        return;
    }
    if listing.records.len() == record_budget {
        listing.over_budget = true;
        listing.records = Vec::new();
    } else {
        listing.records.push(record);
    }
}

/// The thread directories that a listing of `root` reaches, in directory order.
fn retention_thread_directories_blocking(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut directories = Vec::new();
    visit_retention_thread_directories_blocking(root, |path| directories.push(path))?;
    Ok(directories)
}

fn visit_retention_thread_directories_blocking(
    root: &Path,
    mut visit: impl FnMut(PathBuf),
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name() == ARTIFACT_RECLAIM_QUARANTINE {
            continue;
        }
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => visit(entry.path()),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Also returns the artifacts whose transaction markers were listed.
fn scan_retention_root_blocking(
    root: &Path,
    capacity: usize,
) -> std::io::Result<(RetentionScanCandidate, Vec<PathBuf>)> {

    let mut index = Some(RetentionIndex::default());
    let mut candidates_visited = 0_u64;
    let mut transactions = Vec::new();
    // Check the entire root listing before any per-directory staging recovery.
    for directory in retention_thread_directories_blocking(root)? {
        let record_budget = index
            .as_ref()
            .map(|_| capacity.saturating_sub(candidates_visited as usize));
        let transaction_budget = capacity.saturating_sub(transactions.len());
        let Some(listing) =
            list_thread_retention_directory_blocking(&directory, record_budget, transaction_budget)?
        else {
            continue;
        };
        candidates_visited = candidates_visited.saturating_add(listing.candidates);
        transactions.extend(listing.transactions);
        if listing.over_budget {
            index = None;
        }
        let Some(candidate_index) = index.as_mut() else {
            continue;
        };
        for record in listing.records {
            if !candidate_index.insert(record) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "retention index byte totals overflowed",
                ));
            }
        }
    }
    let candidate = match index {
        Some(mut index) => {
            index.near_limit_reconciled = index.is_near_limit();
            RetentionScanCandidate::Indexed(index)
        }
        None => RetentionScanCandidate::Oversized,
    };
    Ok((candidate, transactions))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolOutputArtifactId(uuid::Uuid);

impl Default for ToolOutputArtifactId {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolOutputArtifactId {
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7())
    }
}

impl fmt::Display for ToolOutputArtifactId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for ToolOutputArtifactId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        uuid::Uuid::parse_str(value).map(Self)
    }
}

/// Producer bytes a plain command log did not append after reaching
/// [`MAX_COMMAND_LOG_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandLogCeilingGap {
    pub omitted_bytes: u64,
    /// The log is also incomplete for another reason (output gap, write failure,
    /// capture dropped before finalization), so total loss is unknown.
    pub other_loss: bool,
}

impl CommandLogCeilingGap {
    pub fn metadata(&self) -> Value {
        serde_json::json!({
            "limit_bytes": MAX_COMMAND_LOG_BYTES,
            "omitted_bytes": self.omitted_bytes,
            "other_loss": self.other_loss,
            "recovery_hint": COMMAND_LOG_CEILING_RECOVERY_HINT,
        })
    }
}

#[derive(Debug, Clone)]
pub enum RawOutputArtifact {
    /// EOF was observed without loss and there are no bytes to retain.
    Empty,
    Pending {
        codex_home: PathBuf,
        thread_id: String,
    },
    Stored {
        id: ToolOutputArtifactId,
        path: PathBuf,
        bytes: u64,
        truncated: bool,
        handle: Arc<File>,
        finalized: bool,
        /// Set only for a plain command log that reached its ceiling.
        ceiling_gap: Option<CommandLogCeilingGap>,
    },
    Failed {
        id: Option<ToolOutputArtifactId>,
        message: String,
        owned_path: Option<PathBuf>,
        bytes: u64,
    },
}

impl PartialEq for RawOutputArtifact {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (
                Self::Pending {
                    codex_home: left_home,
                    thread_id: left_thread,
                },
                Self::Pending {
                    codex_home: right_home,
                    thread_id: right_thread,
                },
            ) => left_home == right_home && left_thread == right_thread,
            (
                Self::Stored {
                    id: left_id,
                    path: left_path,
                    bytes: left_bytes,
                    truncated: left_truncated,
                    ..
                },
                Self::Stored {
                    id: right_id,
                    path: right_path,
                    bytes: right_bytes,
                    truncated: right_truncated,
                    ..
                },
            ) => {
                left_id == right_id
                    && left_path == right_path
                    && left_bytes == right_bytes
                    && left_truncated == right_truncated
            }
            (
                Self::Failed {
                    id: left_id,
                    message: left_message,
                    owned_path: left_path,
                    bytes: left_bytes,
                },
                Self::Failed {
                    id: right_id,
                    message: right_message,
                    owned_path: right_path,
                    bytes: right_bytes,
                },
            ) => {
                left_id == right_id
                    && left_message == right_message
                    && left_path == right_path
                    && left_bytes == right_bytes
            }
            _ => false,
        }
    }
}

impl Eq for RawOutputArtifact {}




// A deadline bounds admission, not an already running synchronous filesystem call.
fn remaining_admission_time(deadline: tokio::time::Instant) -> std::io::Result<std::time::Duration> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "artifact admission deadline elapsed",
        ));
    }
    Ok(remaining)
}

fn defer_artifact_sync(path: &Path) {
    let mut registry = lock_retention_registry();
    registry.next_sync = registry.next_sync.saturating_add(1);
    let sequence = registry.next_sync;
    if let Some(directory) = path.parent() {
        registry.pending_sync
            .entry(directory.to_path_buf())
            .or_default()
            .insert(path.to_path_buf(), sequence);
    }
}

fn retire_pending_artifact_sync(path: &Path) {
    let Some(directory) = path.parent() else {
        return;
    };
    let mut registry = lock_retention_registry();
    if let Some(pending) = registry.pending_sync.get_mut(directory) {
        pending.remove(path);
        if pending.is_empty() {
            registry.pending_sync.remove(directory);
        }
    }
}

pub fn artifact_residency_file(
    home: &Path,
    thread_id: &str,
    exclusive: bool,
) -> std::io::Result<File> {
    artifact_residency_file_with_deadline(home, thread_id, exclusive, None)
}

fn artifact_residency_file_with_deadline(
    home: &Path,
    thread_id: &str,
    exclusive: bool,
    deadline: Option<tokio::time::Instant>,
) -> std::io::Result<File> {
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    let directory = home.join("tool-output-residency");
    std::fs::create_dir_all(&directory)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join(format!("{thread_id}.lock")))?;
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    }
    .map_err(std::io::Error::from)?;
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    Ok(file)
}

pub async fn acquire_artifact_residency(
    home: &Path,
    thread_id: &str,
) -> std::io::Result<Arc<File>> {
    let home = home.to_path_buf();
    let thread_id = thread_id.to_string();
    run_blocking_artifact_io(move || {
        artifact_residency_file(&home, &thread_id, false).map(Arc::new)
    })
    .await
}

pub async fn retain_external_rollout_ownership(
    home: &Path,
    thread_id: &str,
    path: &Path,
) -> std::io::Result<()> {
    let roots = [
        home.join(codex_rollout::SESSIONS_SUBDIR),
        home.join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR),
    ];
    // Newly allocated managed rollouts may not have a file or directory yet.
    if roots.iter().any(|root| path.starts_with(root))
        && !path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Ok(());
    }
    let marker = home
        .join("tool-output-residency")
        .join(format!("{thread_id}.external-rollout"));
    let path = path.to_path_buf();
    run_blocking_artifact_io(move || {
        // A resumed rollout can use a canonical Windows path (including
        // verbatim prefixes) even when the configured home uses DOS spelling.
        // Compare parents because the plain rollout may be materialized lazily.
        if let Some(parent) = path.parent()
            && let Ok(parent) = parent.canonicalize()
            && roots.iter().any(|root| {
                root.canonicalize()
                    .is_ok_and(|root| parent.starts_with(root))
            })
        {
            return Ok(());
        }
        // An unresolvable path does not prove home-local ownership.
        let bytes = serde_json::to_vec(&path).map_err(std::io::Error::other)?;
        write_bytes_atomically(&marker, &bytes)
    })
    .await
}

/// Flush artifacts before the rollout containing their references becomes
/// durable. Failed barriers retain their work; concurrent writes retain a newer
/// sequence and cannot be acknowledged by an older barrier.
pub async fn sync_tool_output_artifacts(
    codex_home: &Path,
    thread_id: &str,
) -> std::io::Result<()> {
    let directory = codex_home.join("tool-output").join(thread_id);
    // Preserve the full dirty-snapshot durability contract. The common empty
    // barrier needs no blocking worker; writes arriving after this observation
    // remain pending for the next barrier, just as with the worker snapshot.
    if !lock_retention_registry()
        .pending_sync
        .contains_key(&directory)
    {
        return Ok(());
    }
    run_blocking_artifact_io(move || {
        let pending = lock_retention_registry()
            .pending_sync
            .get(&directory)
            .map(|files| files.iter().map(|(path, seq)| (path.clone(), *seq)).collect::<Vec<_>>())
            .unwrap_or_default();
        if pending.is_empty() {
            return Ok(());
        }
        #[cfg(windows)]
        let sharing_retry_deadline = OnceLock::new();
        sync_artifact_files(&pending, |path| {
            // Windows fsync needs write access even for immutable data.
            #[cfg(windows)]
            let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(path);
            let open = || std::fs::OpenOptions::new().read(true).write(true).open(path);
            let opened = open();
            #[cfg(windows)]
            let opened =
                retry_artifact_sync_open(path, opened, &sharing_retry_deadline, open);
            match opened {
                Ok(file) => file.sync_all(),
                // Only an owner-confirmed removal retires pending durability.
                // A missing file by itself may be lost referenced evidence.
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && !lock_retention_registry()
                            .pending_sync
                            .get(&directory)
                            .is_some_and(|files| files.contains_key(path)) =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            }
            .inspect_err(|error| {
                tracing::warn!(artifact = %path.display(), %error, "tool-output artifact sync failed");
            })
        })?;
        sync_directory(&directory)?;
        let mut registry = lock_retention_registry();
        if let Some(files) = registry.pending_sync.get_mut(&directory) {
            for (path, sequence) in pending {
                if files.get(&path) == Some(&sequence) {
                    files.remove(&path);
                }
            }
            if files.is_empty() {
                registry.pending_sync.remove(&directory);
            }
        }
        Ok(())
    })
    .await
}

#[cfg(windows)]
fn retry_artifact_sync_open(
    path: &Path,
    mut result: std::io::Result<File>,
    deadline: &OnceLock<std::time::Instant>,
    open: impl Fn() -> std::io::Result<File>,
) -> std::io::Result<File> {
    use std::time::Duration;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

    let is_sharing_violation = |result: &std::io::Result<File>| {
        result.as_ref().is_err_and(|error| {
            error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
        })
    };
    if !is_sharing_violation(&result) {
        return result;
    }

    // A reader can still hold an in-flight authentication lease after cache
    // invalidation, or be in another process. Give those handles time to
    // close without relaxing their sharing mode. All workers in this barrier
    // share one contention window; queued files cannot each extend it.
    let deadline = *deadline.get_or_init(|| {
        Instant::now() + immutable_snapshot_cache::LEASE_TTL + Duration::from_secs(1)
    });
    let mut delay = Duration::from_millis(10);
    tracing::debug!(artifact = %path.display(), "waiting for tool-output artifact sharing");
    while is_sharing_violation(&result) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(delay.min(remaining));
        result = open();
        delay = (delay * 2).min(Duration::from_millis(80));
    }
    result
}

/// Keep file fsyncs inside the blocking barrier, with bounded parallelism. The
/// scope joins every worker even on error, before directory sync or acknowledgement.
fn sync_artifact_files(
    pending: &[(PathBuf, u64)],
    sync_file: impl Fn(&Path) -> std::io::Result<()> + Sync,
) -> std::io::Result<()> {
    const MAX_CONCURRENT_SYNCS: usize = 8;
    if pending.len() <= 1 {
        return pending.iter().try_for_each(|(path, _)| sync_file(path));
    }
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for chunk in pending.chunks(pending.len().div_ceil(MAX_CONCURRENT_SYNCS)) {
            let sync_file = &sync_file;
            workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                chunk.iter().try_for_each(|(path, _)| sync_file(path))
            })?);
        }
        workers.into_iter().try_for_each(|worker| {
            worker
                .join()
                .map_err(|_| std::io::Error::other("artifact sync worker panicked"))?
        })
    })
}






// A duplicated handle can share its lock with the retained artifact handle.
// Keep explicit unlock ownership until the async caller accepts the worker result.
struct LockedOutputFile(Option<File>);

impl LockedOutputFile {
    #[expect(
        clippy::expect_used,
        reason = "The owned handle is initialized once and taken only while consuming this wrapper"
    )]
    fn into_file(mut self) -> File {
        self.0.take().expect("locked output file ownership")
    }
}

impl Drop for LockedOutputFile {
    fn drop(&mut self) {
        if let Some(file) = self.0.as_ref() {
            let _ = file.unlock();
        }
    }
}

async fn lock_output_file(file: tokio::fs::File) -> std::io::Result<tokio::fs::File> {
    let file = file.into_std().await;
    let file = run_blocking_artifact_io(move || {
        file.try_lock()?;
        let file = LockedOutputFile(Some(file));
        Ok(file)
    })
    .await?;
    Ok(tokio::fs::File::from_std(file.into_file()))
}

#[expect(
    clippy::expect_used,
    reason = "The wrapper is initialized with this handle and consumed only after unlocking"
)]
async fn unlock_output_file(file: tokio::fs::File) -> std::io::Result<()> {
    let file = LockedOutputFile(Some(file.into_std().await));
    run_blocking_artifact_io(move || {
        let result = file
            .0
            .as_ref()
            .expect("locked output file ownership")
            .unlock();
        if result.is_ok() {
            drop(file.into_file());
        }
        result
    })
    .await
}

#[cfg(windows)]
fn reopen_artifact_for_replacement(handle: &File) -> std::io::Result<File> {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
    use windows_sys::Win32::Storage::FileSystem::ReOpenFile;

    // Reopen the pinned object, not its potentially rebound pathname. Unlike
    // DuplicateHandle, this gives the writer its own cursor and lock owner.
    // SAFETY: the borrowed File keeps the input handle live during this call.
    let reopened = unsafe {
        ReOpenFile(
            handle.as_raw_handle(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if reopened == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile returned a newly owned, non-invalid file handle.
    Ok(unsafe { File::from_raw_handle(reopened) })
}

#[cfg(unix)]
fn reopen_artifact_for_replacement(handle: &File, path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::MetadataExt;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    configure_no_follow_open(&mut options);
    let reopened = options.open(path)?;
    let original = handle.metadata()?;
    let observed = reopened.metadata()?;
    if !observed.is_file() || original.dev() != observed.dev() || original.ino() != observed.ino() {
        return Err(std::io::Error::other("artifact path no longer names the retained file"));
    }
    Ok(reopened)
}

async fn lock_artifact_handle(handle: &Arc<File>, _path: &Path) -> std::io::Result<tokio::fs::File> {
    let handle = Arc::clone(handle);
    #[cfg(unix)]
    let path = _path.to_path_buf();
    let locked = run_blocking_artifact_io(move || {
        #[cfg(windows)]
        let file = reopen_artifact_for_replacement(&handle)?;
        #[cfg(unix)]
        let file = reopen_artifact_for_replacement(&handle, &path)?;
        #[cfg(not(any(windows, unix)))]
        let file = handle.try_clone()?;
        file.try_lock()?;
        let mut locked = LockedOutputFile(Some(file));
        if let Some(file) = locked.0.as_mut() {
            file.seek(SeekFrom::Start(0))?;
        }
        Ok(locked)
    })
    .await?;
    Ok(tokio::fs::File::from_std(locked.into_file()))
}


async fn unlock_created_output_file(file: File) -> std::io::Result<File> {
    run_blocking_artifact_io(move || {
        file.unlock()?;
        Ok(file)
    })
    .await
}

impl RawOutputArtifact {
    /// Point-in-time recovery facts, not a retention lease or proof of delivery.
    /// Unknown producer loss must not be reported as zero missing bytes.
    pub fn output_reference(artifact: Option<&Self>) -> Value {
        let ceiling = match artifact {
            Some(Self::Stored { ceiling_gap: Some(gap), finalized, .. }) => Some((*gap, *finalized)),
            _ => None,
        };
        let (owner, id, bytes, complete, availability) = match artifact {
            Some(Self::Empty) => (None, None, Some(0), true, "unavailable"),
            Some(Self::Pending { thread_id, .. }) =>
                (Some(thread_id.as_str()), None, None, false, "pending"),
            Some(Self::Stored { id, path, bytes, finalized, truncated, .. }) => (
                path.parent().and_then(Path::file_name).and_then(|name| name.to_str()),
                Some(*id), Some(*bytes), *finalized && !*truncated,
                if *finalized { "available" } else { "pending" },
            ),
            Some(Self::Failed { id, owned_path, bytes, .. }) => (
                owned_path.as_deref().and_then(Path::parent)
                    .and_then(Path::file_name).and_then(|name| name.to_str()),
                *id, Some(*bytes), false,
                if id.is_some() { "unknown" } else { "unavailable" },
            ),
            None => (None, None, None, false, "unavailable"),
        };
        let mut reference = serde_json::json!({
            "owner_thread_id": owner,
            "artifact_id": id.map(|id| id.to_string()),
            "capture_complete": complete,
            "retained_bytes": bytes,
            // A finalized ceiling gap is exact unless another loss also occurred.
            "missing_bytes": if complete { Some(0u64) } else {
                ceiling.filter(|(gap, finalized)| *finalized && !gap.other_loss)
                    .map(|(gap, _)| gap.omitted_bytes)
            },
            "retrieval_availability": availability,
        });
        if !complete {
            reference["missing_bytes_reason"] = match ceiling {
                Some((gap, finalized)) => format!(
                    "Capture stopped at the {MAX_COMMAND_LOG_BYTES}-byte per-command log ceiling; {} producer bytes after it were not captured{}{}. {COMMAND_LOG_CEILING_RECOVERY_HINT}",
                    gap.omitted_bytes,
                    if finalized { "" } else { " so far" },
                    if gap.other_loss { "; other producer loss is not quantified" } else { "" },
                ).into(),
                None => "Producer loss is not quantified; pending capture or retained bytes alone do not establish total output.".into(),
            };
        }
        if let Some(id) = id {
            reference["recovery"] = serde_json::json!({
                "tool":"read_tool_output", "arguments":{
                    "artifact_id":id.to_string(),
                    "selectors":[{"kind":"tail","lines":200,"max_bytes":4096}]
                }
            });
        }
        reference
    }

    pub fn is_plain_command_log(&self) -> bool {
        matches!(self, Self::Stored { path, .. } | Self::Failed { owned_path: Some(path), .. }
            if path.parent().and_then(|p| p.parent()).and_then(|p| p.file_name())
                == Some(std::ffi::OsStr::new("command-output")))
    }

    pub fn capture_finalized_complete(&self) -> bool {
        matches!(
            self,
            Self::Stored {
                finalized: true,
                truncated: false,
                ..
            }
        )
    }


    pub fn pending(codex_home: &Path, thread_id: &str) -> Self {
        Self::Pending {
            codex_home: codex_home.to_path_buf(),
            thread_id: thread_id.to_string(),
        }
    }

    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending { .. })
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Failed {
            id: None,
            message: message.into(),
            owned_path: None,
            bytes: 0,
        }
    }

    pub fn render_for_model(&self) -> String {
        match self {
            Self::Empty | Self::Pending { .. } => String::new(),
            Self::Stored {
                id,
                bytes,
                truncated,
                ..
            } => {
                let suffix = if *truncated {
                    ", incomplete capture"
                } else {
                    ""
                };
                format!("Raw output artifact: {id} ({bytes} bytes retained{suffix})")
            }
            Self::Failed {
                id: Some(id),
                bytes,
                ..
            } => format!("Raw output artifact {id} unavailable ({bytes} bytes retained)"),
            Self::Failed { .. } => "Raw output artifact unavailable".to_string(),
        }
    }

    pub fn model_projection(
        &self,
    ) -> (Option<ToolOutputArtifactId>, Option<u64>, Option<String>) {
        match self {
            Self::Empty => (None, Some(0), None),
            Self::Pending { .. } => (None, None, None),
            Self::Stored { id, bytes, .. } => (Some(*id), Some(*bytes), None),
            Self::Failed { id, bytes, .. } if self.is_plain_command_log() => (
                *id, Some(*bytes), Some("command log capture is incomplete".to_string()),
            ),
            Self::Failed { .. } => (
                None,
                None,
                Some("raw output artifact storage failed".to_string()),
            ),
        }
    }

    /// Format a recovery notice only for coordinates supplied by the output
    /// producer for the retained source, not inferred from the rendered text.
    pub fn reduction_notice(
        &self,
        source: &str,
        first_omitted_lines: Option<(usize, usize)>,
    ) -> Option<String> {
        let Self::Stored { id, bytes, .. } = self else {
            return None;
        };
        if *bytes != source.len() as u64 {
            return None;
        }
        let (start, end) = first_omitted_lines?;
        // The first recovery request stays bounded even for a large contiguous omission.
        let end = end.min(start.saturating_add(199));
        if start == 0 || start > end || source.lines().nth(end - 1).is_none() {
            return None;
        }
        Some(format!(
            "[command output reduced; recover the first omitted lines with read_tool_output: {{\"artifact_id\":\"{id}\",\"selectors\":[{{\"kind\":\"lines\",\"start\":{start},\"end\":{end}}}]}}. Selection completeness does not mean full artifact delivery; do not rerun the producer.]"
        ))
    }

    pub fn retained_bytes(&self) -> Option<u64> {
        match self {
            Self::Empty => Some(0),
            Self::Pending { .. } => None,
            Self::Stored { bytes, .. } => Some(*bytes),
            Self::Failed { .. } => None,
        }
    }

    /// Exclusive end that recovery selectors over this capture's stream offsets
    /// may name. A live writer has not received the producer's coalesced bytes
    /// yet, and readers wait for finish, which appends them; only finalized
    /// lengths are final. Live retention never exceeds the raw cap.
    pub fn recovery_selector_bound(&self) -> Option<u64> {
        match self {
            Self::Stored {
                bytes,
                finalized: true,
                ..
            } => Some(*bytes),
            Self::Stored { bytes, .. } => Some((*bytes).max(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64)),
            Self::Empty | Self::Pending { .. } | Self::Failed { .. } => None,
        }
    }

    pub fn retention_limit_hit(&self) -> bool {
        matches!(self, Self::Stored { ceiling_gap: Some(_), .. })
            || !self.is_plain_command_log() && matches!(
                self,
                Self::Stored {
                    truncated: true,
                    ..
                }
            )
    }

    pub fn retention_limit_reason(&self) -> Option<&'static str> {
        if matches!(self, Self::Stored { ceiling_gap: Some(_), .. }) {
            return Some("per_command_log_ceiling");
        }
        self.retention_limit_hit()
            .then_some("per_artifact_safety_limit")
    }
}

// Use one bounded staging buffer in place of Tokio File's write buffer:
// borrowed output is copied once, and its write and hash share that copy.
// The lock and any residency lease also stay with the worker if the async
// caller stops waiting for a write in progress.
async fn write_raw_output_with_hash(
    file: tokio::fs::File,
    retained: &[u8],
    residency: Option<Arc<File>>,
) -> std::io::Result<(tokio::fs::File, String)> {
    struct RawWrite {
        file: LockedOutputFile,
        _residency: Option<Arc<File>>,
        buffer: Vec<u8>,
        digest: Sha256,
    }

    let mut write = RawWrite {
        file: LockedOutputFile(Some(file.into_std().await)),
        _residency: residency,
        buffer: Vec::with_capacity(retained.len().min(RAW_OUTPUT_WRITE_CHUNK_BYTES)),
        digest: Sha256::new(),
    };
    let mut chunks = retained.chunks(RAW_OUTPUT_WRITE_CHUNK_BYTES).peekable();
    loop {
        write.buffer.clear();
        if let Some(chunk) = chunks.next() {
            write.buffer.extend_from_slice(chunk);
        }
        let last = chunks.peek().is_none();
        let (next_write, sha256) = run_blocking_artifact_io(move || {
            let file = write
                .file
                .0
                .as_mut()
                .ok_or_else(|| std::io::Error::other("raw output writer lost its file"))?;
            if !write.buffer.is_empty() {
                file.write_all(&write.buffer)?;
                write.digest.update(&write.buffer);
            }
            let sha256 = last.then(|| hex::encode(std::mem::take(&mut write.digest).finalize()));
            Ok((write, sha256))
        })
        .await?;
        if let Some(sha256) = sha256 {
            return Ok((tokio::fs::File::from_std(next_write.file.into_file()), sha256));
        }
        write = next_write;
    }
}

pub async fn create_raw_output_artifact(
    codex_home: &Path,
    thread_id: &str,
    output: &[u8],
) -> RawOutputArtifact {
    create_raw_output_artifact_inner(codex_home, thread_id, output, true).await
}

async fn create_raw_output_artifact_inner(
    codex_home: &Path,
    thread_id: &str,
    output: &[u8],
    durable: bool,
) -> RawOutputArtifact {
    let directory = codex_home.join("tool-output").join(thread_id);
    let residency = match acquire_artifact_residency(codex_home, thread_id).await {
        Ok(owner) => owner,
        Err(error) => {
            return RawOutputArtifact::unavailable(format!(
                "artifact residency is unavailable: {error}"
            ));
        }
    };
    if let Err(err) = tokio::fs::create_dir_all(&directory).await {
        return RawOutputArtifact::unavailable(format!(
            "failed to create `{}`: {err}",
            directory.display()
        ));
    }
    let retention_token = match capture_retention_token_async(&directory).await {
        Ok(token) => token,
        Err(error) => {
            return RawOutputArtifact::unavailable(format!(
                "failed to prepare `{}` for creation: {error}",
                directory.display()
            ));
        }
    };

    let id = ToolOutputArtifactId::new();
    let path = directory.join(format!("{id}.log"));
    let retained = &output[..output.len().min(MAX_RAW_OUTPUT_ARTIFACT_BYTES)];
    let truncated = retained.len() != output.len();
    match tokio::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .await
    {
        Ok(file) => {
            let file = match lock_output_file(file).await {
                Ok(file) => file,
                Err(err) => {
                    return failed_with_owned_path(
                        path.clone(),
                        0,
                        format!("failed to lock `{}` for creation: {err}", path.display()),
                        Some(&retention_token),
                    )
                    .await;
                }
            };
            let (mut file, retained_sha256) =
                match write_raw_output_with_hash(file, retained, Some(Arc::clone(&residency))).await
                {
                    Ok(written) => written,
                    Err(err) => {
                        return failed_with_owned_path(
                            path.clone(),
                            0,
                            format!("failed to write `{}`: {err}", path.display()),
                            Some(&retention_token),
                        )
                        .await;
                    }
                };
            if let Err(err) = file.flush().await {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    format!("failed to flush `{}`: {err}", path.display()),
                    Some(&retention_token),
                )
                .await;
            }
            if durable
                && let Err(error) = write_raw_capture_metadata(
                    &path,
                    Some(id),
                    retained.len() as u64,
                    !truncated,
                    retained_sha256,
                )
                .await
            {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    format!("failed to persist raw capture status: {error}"),
                    Some(&retention_token),
                )
                .await;
            }
            let file = file.into_std().await;
            let file = match unlock_created_output_file(file).await {
                Ok(file) => file,
                Err(err) => {
                    return failed_with_owned_path(
                        path.clone(),
                        retained.len() as u64,
                        format!(
                            "failed to unlock `{}` after creation: {err}",
                            path.display()
                        ),
                        Some(&retention_token),
                    )
                    .await;
                }
            };
            let handle = Arc::new(file);
            // Lazy creation can be published before the writer's optional finish.
            defer_artifact_sync(&path);
            enforce_retention_after_upsert(
                &directory,
                &path,
                &retention_token,
            )
            .await;
            RawOutputArtifact::Stored {
                id,
                path,
                bytes: retained.len() as u64,
                truncated,
                handle,
                finalized: durable,
                ceiling_gap: None,
            }
        }
        Err(err) => {
            enforce_retention_after_observation(&directory, &path, &retention_token).await;
            RawOutputArtifact::unavailable(format!("failed to create `{}`: {err}", path.display()))
        }
    }
}

// A compact variant of the existing metadata sidecar. No stream reread/hash or
// second retention object is needed just to preserve final capture status.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawCaptureMetadata {
    raw_capture_version: u8,
    artifact_id: String,
    retained_bytes: u64,
    capture_complete: bool,
    #[serde(default)]
    retained_sha256: Option<String>,
}

async fn invalidate_raw_capture_metadata(path: &Path) -> std::io::Result<()> {
    // The directory entry is part of this data generation even if a later
    // replacement write fails before publishing a new status sidecar.
    defer_artifact_sync(path);
    let metadata_path = logical_metadata_path(path);
    match tokio::fs::remove_file(&metadata_path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // Callers hold the base log's exclusive lock, so this removal is
    // owner-confirmed: retire the obsolete sidecar's durability obligation
    // (the base log entry above covers the directory). A stale entry would
    // fail every later barrier with NotFound if no replacement is published.
    retire_pending_artifact_sync(&metadata_path);
    Ok(())
}

// Call only while holding the base log's exclusive lock. Invalidate before
// mutation, so cancellation or a partial status write can never retain true.
async fn write_raw_capture_metadata(
    path: &Path,
    id: Option<ToolOutputArtifactId>,
    retained_bytes: u64,
    capture_complete: bool,
    retained_sha256: String,
) -> std::io::Result<u64> {
    let id = id.ok_or_else(|| std::io::Error::other("raw capture has no artifact identity"))?;
    let bytes = serde_json::to_vec(&RawCaptureMetadata {
        raw_capture_version: 2,
        artifact_id: id.to_string(),
        retained_bytes,
        capture_complete,
        retained_sha256: Some(retained_sha256),
    })
    .map_err(std::io::Error::other)?;
    let metadata_path = logical_metadata_path(path);
    run_blocking_artifact_io(move || {
        codex_file_system::write_bytes_atomically_without_sync(&metadata_path, &bytes)?;
        defer_artifact_sync(&metadata_path);
        Ok(bytes.len() as u64)
    })
    .await
}

fn logical_metadata_path(path: &Path) -> PathBuf {
    path.with_extension("meta.json")
}

fn logical_segment_path(path: &Path, index: u32) -> PathBuf {
    if index == 0 {
        path.to_path_buf()
    } else {
        path.with_extension(format!("segment-{index:06}"))
    }
}

fn logical_transaction_path(path: &Path) -> PathBuf {
    path.with_extension(LOGICAL_ARTIFACT_TRANSACTION_EXTENSION)
}

fn begin_logical_artifact_transaction(
    path: &Path,
    preserve_base_segment: bool,
) -> std::io::Result<()> {
    reconcile_logical_artifact_transaction(path)?;
    let transaction_path = logical_transaction_path(path);
    let mut transaction = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&transaction_path)?;
    let write = transaction
        .write_all(if preserve_base_segment {
            LOGICAL_ARTIFACT_ATTACH_TRANSACTION_BYTES
        } else {
            LOGICAL_ARTIFACT_CREATE_TRANSACTION_BYTES
        })
        .and_then(|()| transaction.sync_all())
        .and_then(|()| sync_parent_directory(&transaction_path));
    if let Err(err) = write {
        drop(transaction);
        let _ = std::fs::remove_file(&transaction_path);
        let _ = sync_parent_directory(&transaction_path);
        return Err(err);
    }
    Ok(())
}

fn finish_logical_artifact_transaction(path: &Path) -> std::io::Result<()> {
    let transaction_path = logical_transaction_path(path);
    match std::fs::remove_file(&transaction_path) {
        Ok(()) => sync_parent_directory(&transaction_path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}


fn reconcile_logical_artifact_transaction(path: &Path) -> std::io::Result<()> {
    let transaction_path = logical_transaction_path(path);
    let invalid_marker = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "invalid logical artifact transaction marker `{}`",
                transaction_path.display()
            ),
        )
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    configure_no_follow_open(&mut options);
    let file = match options.open(&transaction_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let metadata = file.metadata()?;
    let max_marker_bytes = LOGICAL_ARTIFACT_CREATE_TRANSACTION_BYTES
        .len()
        .max(LOGICAL_ARTIFACT_ATTACH_TRANSACTION_BYTES.len());
    if !metadata.is_file()
        || metadata_is_reparse_point(&metadata)
        || metadata.len() > max_marker_bytes as u64
    {
        return Err(invalid_marker());
    }
    // Validate and read the same object. Bound the read even if another writer
    // grows the marker after its handle metadata was observed.
    let mut transaction_bytes = Vec::with_capacity(max_marker_bytes + 1);
    file.take((max_marker_bytes + 1) as u64)
        .read_to_end(&mut transaction_bytes)?;
    let preserve_base_segment = transaction_bytes == LOGICAL_ARTIFACT_ATTACH_TRANSACTION_BYTES;
    if !preserve_base_segment && transaction_bytes != LOGICAL_ARTIFACT_CREATE_TRANSACTION_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "invalid logical artifact transaction marker `{}`",
                transaction_path.display()
            ),
        ));
    }

    let metadata_bytes = match read_artifact_metadata_bounded(&logical_metadata_path(path)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        // A temporarily unreadable committed metadata file is not evidence of
        // an uncommitted family. Preserve every segment for a later recovery.
        Err(error) => return Err(error),
    };
    let metadata_bytes =
        metadata_bytes.filter(|bytes| serde_json::from_slice::<RawCaptureMetadata>(bytes).is_err());
    let metadata = metadata_bytes
        .map(|bytes| -> std::io::Result<LogicalArtifactMetadata> {
            let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("corrupt artifact metadata; preserving family: {error}"),
                )
            })?;
            if value.get("version").and_then(serde_json::Value::as_u64)
                != Some(u64::from(LOGICAL_ARTIFACT_METADATA_VERSION))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "unsupported artifact metadata version; preserving family",
                ));
            }
            serde_json::from_value(value).map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("corrupt artifact metadata; preserving family: {error}"),
                )
            })
        })
        .transpose()?;
    if let Some(metadata) = metadata {
        let retained = metadata
            .segments
            .iter()
            .map(|segment| logical_segment_path(path, segment.index))
            .collect::<BTreeSet<_>>();
        if let Some(directory) = path.parent() {
            let stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            for entry in std::fs::read_dir(directory)? {
                let entry = entry?;
                let candidate = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let is_segment =
                    name == format!("{stem}.log") || name.starts_with(&format!("{stem}.segment-"));
                if is_segment && !retained.contains(&candidate) {
                    #[cfg(windows)]
                    let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(&candidate);
                    match std::fs::remove_file(candidate) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        finish_logical_artifact_transaction(path)
    } else if preserve_base_segment {
        if let Some(directory) = path.parent() {
            let stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            for entry in std::fs::read_dir(directory)? {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(&format!("{stem}.segment-")) {
                    let candidate = entry.path();
                    #[cfg(windows)]
                    let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(&candidate);
                    match std::fs::remove_file(candidate) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        finish_logical_artifact_transaction(path)
    } else {
        remove_logical_artifact_files(path)
    }
}


fn normalized_unavailable_ranges(
    canonical_bytes: u64,
    canonical_ranges: &[CanonicalByteRange],
    retained_bytes: u64,
) -> Vec<CanonicalByteRange> {
    let mut ranges = canonical_ranges
        .iter()
        .map(|range| {
            CanonicalByteRange::new(
                range.start.min(canonical_bytes),
                range.end.min(canonical_bytes),
            )
        })
        .filter(|range| !range.is_empty())
        .collect::<Vec<_>>();
    if retained_bytes < canonical_bytes {
        ranges.push(CanonicalByteRange::new(retained_bytes, canonical_bytes));
    }
    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut normalized: Vec<CanonicalByteRange> = Vec::new();
    for range in ranges {
        if let Some(previous) = normalized.last_mut()
            && range.start <= previous.end
        {
            previous.end = previous.end.max(range.end);
            continue;
        }
        normalized.push(range);
    }
    normalized
}

struct StagedCanonicalOutput {
    directory: PathBuf,
    id: ToolOutputArtifactId,
    canonical: CanonicalToolResult,
    metadata_budget: CanonicalMetadataBudget,
    existing_bytes: Option<u64>,
    prepared: PreparedCanonicalCommit,
    segments: Vec<StagedLogicalSegment>,
    base_lease: Option<File>,
    _residency: Arc<File>,
    _stage_owner: StageOwner,
}

struct PreparedCanonicalCommit {
    budget: u64,
    retained_bytes: u64,
    complete: bool,
    digest_matches_canonical: bool,
    unavailable_ranges: Vec<CanonicalByteRange>,
    metadata_bytes: Vec<u8>,
}

impl PreparedCanonicalCommit {
    fn new(
        canonical: &CanonicalToolResult,
        id: ToolOutputArtifactId,
        metadata_budget: &CanonicalMetadataBudget,
        existing_bytes: Option<u64>,
        staged_segments: &[StagedLogicalSegment],
        limit: Option<u64>,
    ) -> Result<Self, String> {
        if canonical.sha256.len() != 64
            || !canonical.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !canonical.json_pointers.all_ranges_within(canonical.exact_bytes)
            || !canonical.sections.iter().all(|section| {
                section.canonical_range.is_none_or(|range| {
                    range.start <= range.end && range.end <= canonical.exact_bytes
                })
            })
        {
            return Err("canonical artifact digest or recovery address metadata is invalid".into());
        }
        let budget = metadata_budget.for_segments(staged_segments.len())?;
        let ceiling = MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD.min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL);
        let staged_len = staged_segments
            .last()
            .map_or_else(|| existing_bytes.unwrap_or_default(), |segment| segment.range.end);
        let retained_bytes = staged_len.min(limit.unwrap_or_else(|| {
            existing_bytes.unwrap_or_default().saturating_add(ceiling.saturating_sub(budget))
        }));
        let retained = &canonical.bytes[..retained_bytes as usize];
        let segments = existing_bytes
            .into_iter()
            .map(|end| LogicalArtifactSegment {
                index: 0,
                range: CanonicalByteRange::new(0, end),
            })
            .chain(staged_segments.iter().filter_map(|segment| {
                retained_staged_segment(segment, retained_bytes)
            }))
            .collect();
        let unavailable_ranges = normalized_unavailable_ranges(
            canonical.exact_bytes,
            &canonical.unavailable_ranges,
            retained_bytes,
        );
        let complete = retained_bytes == canonical.exact_bytes && canonical.unavailable_ranges.is_empty();
        let retained_digest = hex::encode(Sha256::digest(retained));
        let digest_matches_canonical = retained_digest == canonical.sha256;
        if complete && !digest_matches_canonical {
            return Err("retained bytes do not match the claimed canonical digest".into());
        }
        let metadata = LogicalArtifactMetadata {
            version: LOGICAL_ARTIFACT_METADATA_VERSION,
            artifact_id: id.to_string(),
            canonical_kind: canonical.kind,
            canonical_sha256: canonical.sha256.clone(),
            retained_sha256: Some(retained_digest),
            canonical_bytes: canonical.exact_bytes,
            retained_bytes,
            capture_complete: canonical.complete,
            complete,
            unavailable_ranges: unavailable_ranges.clone(),
            json_pointers: canonical.json_pointers.clone(),
            sections: canonical.sections.clone(),
            line_starts: metadata_budget.line_starts(retained, canonical.bytes.len()),
            segments,
        };
        let metadata_bytes = serde_json::to_vec(&metadata)
            .map_err(|err| format!("failed to serialize artifact metadata: {err}"))?;
        Ok(Self { budget, retained_bytes, complete, digest_matches_canonical, unavailable_ranges, metadata_bytes })
    }
}

impl StagedCanonicalOutput {
    fn failed(&self, error: String) -> CanonicalOutputArtifact {
        let retained_bytes = self.existing_bytes.unwrap_or_default();
        CanonicalOutputArtifact {
            id: Some(self.id),
            retained_bytes,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                self.canonical.exact_bytes, &self.canonical.unavailable_ranges, retained_bytes,
            ),
            error: Some(error),
        }
    }

    fn prepare_smaller(
        mut self,
        retained_bytes: u64,
        deadline: tokio::time::Instant,
    ) -> Result<CanonicalOutputArtifact, Box<Self>> {
        if tokio::time::Instant::now() >= deadline {
            return Ok(self.failed("artifact retention changed during staged prefix preparation".into()));
        }
        self.prepared.metadata_bytes = Vec::new();
        match PreparedCanonicalCommit::new(
            &self.canonical, self.id, &self.metadata_budget, self.existing_bytes,
            &self.segments, Some(retained_bytes),
        ) {
            Ok(prepared) => {
                self.prepared = prepared;
                Err(Box::new(self))
            }
            Err(error) => Ok(self.failed(error)),
        }
    }
}

async fn commit_staged_canonical_output(
    mut staged: StagedCanonicalOutput,
    commit: impl Fn(
        StagedCanonicalOutput, OwnedSemaphorePermit, tokio::time::Instant,
    ) -> Result<CanonicalOutputArtifact, Box<StagedCanonicalOutput>>
        + Copy + Send + 'static,
) -> Result<(CanonicalOutputArtifact, Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>), tokio::task::JoinError> {
    let (root, semaphore) = retention_sweep_admission_for_directory(&staged.directory).await?;
    let deadline = tokio::time::Instant::now() + ARTIFACT_STAGE_ADMISSION_WAIT;
    loop {
        let admission_started = std::time::Instant::now();
        let permit =
            match tokio::time::timeout_at(deadline, Arc::clone(&semaphore).acquire_owned()).await {
                Ok(Ok(permit)) => Ok(permit),
                Ok(Err(error)) => Err(format!("failed to admit canonical artifact: {error}")),
                Err(_) => Err("timed out waiting for canonical artifact retention admission".to_owned()),
            };
        record_slow_artifact_commit_phase(&root, "process_admission", admission_started);
        let permit = match permit {
            Ok(permit) => permit,
            Err(error) => {
                record_retention_sweep_permit_failure(&root, &error);
                // Dropping staged also cleans its files and releases the native
                // slot. Keep that I/O off the asynchronous executor.
                return tokio::task::spawn_blocking(move || (staged.failed(error), None)).await;
            }
        };
        // The blocking worker owns admission even if the async coordinator is
        // cancelled. Release it after commit and staging cleanup, not after
        // the separate registration or receipt-completion callback.
        let (result, admission) = tokio::task::spawn_blocking(move || {
            let admission = staged._stage_owner._admission.take();
            (commit(staged, permit, deadline), admission)
        }).await?;
        match result {
            Ok(artifact) => return Ok((artifact, admission)),
            Err(mut retry) => {
                retry._stage_owner._admission = admission;
                staged = *retry;
            }
        }
    }
}

const ARTIFACT_STAGE_WORKERS: usize = 4;
const ARTIFACT_STAGE_BYTE_CAPACITY: u32 = 1024 * 1024 * 1024;
// Well inside the default nested tool timeout; staging itself is short.
const ARTIFACT_STAGE_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(10);


// Separate from retention admission: slow staging does not hold the global
// retention lock. Reserve both worker count and body/metadata workspace before cloning.
async fn admit_artifact_stage(
    canonical: &CanonicalToolResult,
    deadline: tokio::time::Instant,
) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), String> {
    static COUNT: OnceLock<Arc<Semaphore>> = OnceLock::new();
    static BYTES: OnceLock<Arc<Semaphore>> = OnceLock::new();
    admit_artifact_stage_from(
        COUNT.get_or_init(|| Arc::new(Semaphore::new(ARTIFACT_STAGE_WORKERS))),
        BYTES.get_or_init(|| Arc::new(Semaphore::new(ARTIFACT_STAGE_BYTE_CAPACITY as usize))),
        ARTIFACT_STAGE_BYTE_CAPACITY,
        canonical,
        deadline,
    )
    .await
}

// Holders keep both permits until commit, so one parallel batch of reads can
// saturate admission briefly. Wait a bounded time for a release rather than
// discarding the evidence at once. A waiter holds no slot or file, and at most a
// worker permit while it waits for workspace; those waits and native-slot
// admission share one deadline. Dropping it (caller cancellation)
// releases anything acquired and leaves the queue intact; a holder stalled on
// storage still ends the wait at the bound with a named limit.
async fn admit_artifact_stage_from(
    count: &Arc<Semaphore>,
    bytes: &Arc<Semaphore>,
    byte_capacity: u32,
    canonical: &CanonicalToolResult,
    deadline: tokio::time::Instant,
) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), String> {
    let staged_len = canonical_staged_len(canonical) as u64;
    let simple_metadata = canonical.json_pointers.is_empty()
        && canonical.sections.is_empty() && canonical.unavailable_ranges.is_empty();
    // The exact metadata sizing and line scan run only after admission. An
    // address-free result needs only a bounded potential line index; arbitrary
    // addresses reserve their existing sidecar ceiling.
    let metadata_bound = if simple_metadata {
        4096 + 256 + staged_len.saturating_add(1).min(MAX_CANONICAL_LINE_OFFSETS as u64) * 21
            + staged_len.div_ceil(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64).max(1) * 256
    } else {
        // Count into a bounded sink before the storage snapshot clones keys,
        // child directories and section labels.
        canonical_invariant_metadata_bytes(canonical, 0)?;
        MAX_CANONICAL_METADATA_BYTES
    };
    let charge = staged_len.saturating_mul(2)
        .saturating_add(metadata_bound.saturating_mul(3))
        .max(64 * 1024);
    // No release can admit a charge above the whole workspace; do not wait for one.
    let charge = u32::try_from(charge)
        .ok()
        .filter(|charge| *charge <= byte_capacity)
        .ok_or_else(|| "artifact staging byte limit exceeded".to_string())?;
    let count = tokio::time::timeout_at(deadline, Arc::clone(count).acquire_owned())
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|_| tokio::time::Instant::now() < deadline)
        .ok_or_else(|| {
            format!(
                "artifact staging worker limit reached; no worker was released within {}ms",
                ARTIFACT_STAGE_ADMISSION_WAIT.as_millis()
            )
        })?;
    let bytes = tokio::time::timeout_at(deadline, Arc::clone(bytes).acquire_many_owned(charge))
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|_| tokio::time::Instant::now() < deadline)
        .ok_or_else(|| {
            format!(
                "artifact staging byte limit reached; workspace was not released within {}ms",
                ARTIFACT_STAGE_ADMISSION_WAIT.as_millis()
            )
        })?;
    Ok((count, bytes))
}

// Four stable native lock files bound staging across every process sharing a
// home. Each slot records its generation before writing data; after a crash it
// cannot be reused until that exact generation's pending files are reclaimed.
// This is independent of the retention lock, which never covers staging IO.
#[derive(Serialize, Deserialize)]
struct StageSlotRecord {
    thread: String,
    id: String,
    tag: String,
}

struct NativeStageSlot {
    _lock: File,
    root: PathBuf,
    record_path: PathBuf,
    next_path: PathBuf,
}

impl NativeStageSlot {
    fn acquire(home: &Path, deadline: tokio::time::Instant) -> std::io::Result<Self> {
        remaining_admission_time(deadline)?;
        let directory = home.join("tool-output-staging");
        match std::fs::create_dir(&directory) {
            Ok(()) => sync_parent_directory(&directory)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let mut last_error = None;
        for index in 0..4 {
            remaining_admission_time(deadline)?;
            let path = directory.join(format!("slot-{index}.lock"));
            let open = |create| {
                let mut options = File::options();
                options.read(true).write(true).create_new(create);
                configure_no_follow_open(&mut options);
                options.open(&path)
            };
            let file = match open(true) {
                Ok(file) => {
                    file.sync_all()?;
                    sync_parent_directory(&path)?;
                    file
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => open(false)?,
                Err(error) => return Err(error),
            };
            if !file.metadata()?.is_file() {
                return Err(std::io::Error::other("invalid staging slot"));
            }
            remaining_admission_time(deadline)?;
            if let Err(error) = file.try_lock() {
                last_error = Some(std::io::Error::from(error));
                continue;
            }
            remaining_admission_time(deadline)?;
            let mut slot = Self {
                _lock: file,
                root: home.join("tool-output"),
                record_path: path.with_extension("json"),
                next_path: path.with_extension("next"),
            };
            match slot.recover_previous() {
                Ok(()) => {
                    // Finish recovery under the lock, but do not admit an expired slot.
                    remaining_admission_time(deadline)?;
                    return Ok(slot);
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "shared artifact staging capacity exhausted",
            )
        }))
    }

    fn recover_previous(&mut self) -> std::io::Result<()> {
        let mut options = File::options();
        options.read(true);
        configure_no_follow_open(&mut options);
        let file = match options.open(&self.record_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return self.clear(),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() || file.metadata()?.len() > 64 * 1024 {
            return Err(std::io::Error::other(
                "invalid or oversized staging slot record",
            ));
        }
        let mut bytes = Vec::new();
        file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 64 * 1024 {
            return Err(std::io::Error::other(
                "staging slot record grew beyond its limit",
            ));
        }
        if !bytes.is_empty() {
            let record: StageSlotRecord =
                serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
            let thread = Path::new(&record.thread);
            if thread.components().count() != 1
                || !matches!(
                    thread.components().next(),
                    Some(std::path::Component::Normal(_))
                )
            {
                return Err(std::io::Error::other("invalid staging owner namespace"));
            }
            let id = record
                .id
                .parse::<ToolOutputArtifactId>()
                .map_err(std::io::Error::other)?;
            let tag = uuid::Uuid::parse_str(&record.tag).map_err(std::io::Error::other)?;
            cleanup_stage_generation(&self.root.join(thread), id, tag)?;
        }
        self.clear()
    }

    fn record(
        &mut self,
        directory: &Path,
        id: ToolOutputArtifactId,
        tag: uuid::Uuid,
    ) -> std::io::Result<()> {
        if directory.parent() != Some(self.root.as_path()) {
            return Err(std::io::Error::other("invalid staging directory"));
        }
        let record = StageSlotRecord {
            thread: directory
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| std::io::Error::other("invalid staging thread"))?
                .to_owned(),
            id: id.to_string(),
            tag: tag.to_string(),
        };
        let bytes = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
        if bytes.len() > 64 * 1024 {
            return Err(std::io::Error::other(
                "staging slot record exceeds its limit",
            ));
        }
        // The lock inode never moves. A fixed-size, fixed-name next generation
        // makes short writes/crashes retryable without accumulating temp files.
        let mut options = File::options();
        options.write(true).create(true).truncate(true);
        configure_no_follow_open(&mut options);
        let mut file = options.open(&self.next_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&self.next_path, &self.record_path)?;
        sync_parent_directory(&self.record_path)
    }

    fn clear(&mut self) -> std::io::Result<()> {
        let mut changed = false;
        for path in [&self.record_path, &self.next_path] {
            match std::fs::remove_file(path) {
                Ok(()) => changed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if changed {
            sync_parent_directory(&self.record_path)
        } else {
            Ok(())
        }
    }
}

async fn reserve_native_stage_slot(
    home: PathBuf,
    admission: (OwnedSemaphorePermit, OwnedSemaphorePermit),
    deadline: tokio::time::Instant,
) -> Result<
    (
        (OwnedSemaphorePermit, OwnedSemaphorePermit),
        NativeStageSlot,
    ),
    String,
> {
    // The worker, not its cancellable observer, owns admission while storage is blocked.
    tokio::task::spawn_blocking(move || {
        acquire_native_stage_slot_blocking(&home, deadline).map(|slot| (admission, slot))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

fn acquire_native_stage_slot_blocking(
    home: &Path,
    deadline: tokio::time::Instant,
) -> std::io::Result<NativeStageSlot> {
    // Another process can hold every slot. Spend only the time left by
    // in-process admission, including time queued for this worker.
    loop {
        match NativeStageSlot::acquire(home, deadline) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(
                    remaining_admission_time(deadline)?.min(std::time::Duration::from_millis(50)),
                );
            }
            result => return result,
        }
    }
}

fn cleanup_stage_generation(
    directory: &Path,
    id: ToolOutputArtifactId,
    tag: uuid::Uuid,
) -> std::io::Result<()> {
    let segments = MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
        .min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL)
        .div_ceil(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64);
    for index in 0..=segments {
        match std::fs::remove_file(staged_segment_path_for_tag(
            directory,
            id,
            tag,
            index as u32,
        )) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    remove_stage_owner_marker(directory, id, tag)
}

fn remove_stage_owner_marker(
    directory: &Path,
    id: ToolOutputArtifactId,
    tag: uuid::Uuid,
) -> std::io::Result<()> {
    match std::fs::remove_file(directory.join(format!(".{id}.stage-{tag}.stage"))) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}


struct StageOwner {
    directory: PathBuf,
    id: ToolOutputArtifactId,
    tag: uuid::Uuid,
    _file: Option<File>,
    // Drop releases admission only after pending-file cleanup, even when a
    // stalled filesystem holds the commit worker inside this destructor.
    _admission: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
    _shared_slot: Option<NativeStageSlot>,
    pending_segments_installed: bool,
}

impl StageOwner {
    fn acquire(directory: &Path, id: ToolOutputArtifactId, create: bool) -> std::io::Result<Self> {
        let tag = uuid::Uuid::new_v4();
        Self::open(directory, id, tag, create)
    }

    fn open(
        directory: &Path,
        id: ToolOutputArtifactId,
        tag: uuid::Uuid,
        create: bool,
    ) -> std::io::Result<Self> {
        let path = directory.join(format!(".{id}.stage-{tag}.stage"));
        let mut options = File::options();
        options.read(true).write(true).create_new(create);
        configure_no_follow_open(&mut options);
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("invalid artifact stage owner"));
        }
        file.try_lock().map_err(std::io::Error::from)?;
        Ok(Self {
            directory: directory.to_owned(),
            id,
            tag,
            _file: Some(file),
            _admission: None,
            _shared_slot: None,
            pending_segments_installed: false,
        })
    }
}

impl Drop for StageOwner {
    fn drop(&mut self) {
        // The OS lock, not an age or PID guess, proves these files have no
        // other stage owner. Never touch installed canonical segments.
        let cleanup = if self.pending_segments_installed {
            remove_stage_owner_marker(&self.directory, self.id, self.tag)
        } else {
            cleanup_stage_generation(&self.directory, self.id, self.tag)
        };
        if cleanup.is_err() {
            return;
        }
        if let Some(slot) = self._shared_slot.as_mut()
            && let Err(error) = slot.clear()
        {
            tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact staging slot remains retryable");
        }
    }
}

fn recover_abandoned_stages(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some((id, tag)) = name
            .strip_prefix('.')
            .and_then(|name| name.strip_suffix(".stage"))
            .and_then(|name| name.split_once(".stage-"))
            .and_then(|(id, tag)| {
                Some((
                    id.parse::<ToolOutputArtifactId>().ok()?,
                    uuid::Uuid::parse_str(tag).ok()?,
                ))
            })
        {
            // A live stage keeps this exclusive lock through commit/rollback.
            if let Ok(owner) = StageOwner::open(directory, id, tag, false) {
                drop(owner);
            }
        }
    }
    // Upgrade cleanup for pre-manifest stages is allowed only when the whole
    // thread has no live reader/writer, including another process's session.
    let Some(home) = directory.parent().and_then(Path::parent) else {
        return;
    };
    let Some(thread) = directory.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let Ok(_exclusive) = artifact_residency_file(home, thread, true) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name
            .strip_prefix('.')
            .and_then(|name| name.split_once(".segment-"))
            .is_some_and(|(owner, suffix)| {
                owner.split_once(".stage-").map_or_else(
                    || owner.parse::<ToolOutputArtifactId>().is_ok(),
                    |(id, tag)| {
                        id.parse::<ToolOutputArtifactId>().is_ok()
                            && uuid::Uuid::parse_str(tag).is_ok()
                    },
                ) && suffix.strip_suffix(".pending").is_some_and(|index| {
                    index.len() == 6 && index.bytes().all(|b| b.is_ascii_digit())
                })
            })
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

struct StagedLogicalSegment {
    index: u32,
    range: CanonicalByteRange,
    path: PathBuf,
    shared: bool,
}

fn staged_logical_segment_path(owner: &StageOwner, index: u32) -> PathBuf {
    staged_segment_path_for_tag(&owner.directory, owner.id, owner.tag, index)
}

fn staged_segment_path_for_tag(
    directory: &Path,
    id: ToolOutputArtifactId,
    tag: uuid::Uuid,
    index: u32,
) -> PathBuf {
    directory.join(format!(".{id}.stage-{tag}.segment-{index:06}.pending"))
}

fn remove_staged_logical_segments_blocking(segments: &[StagedLogicalSegment]) {
    for segment in segments {
        let _ = std::fs::remove_file(&segment.path);
    }
}

fn write_staged_logical_segment_blocking(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn stage_logical_segments_blocking(
    owner: &StageOwner,
    bytes: &[u8],
    canonical_start: u64,
    first_index: u32,
) -> Result<Vec<StagedLogicalSegment>, (u64, PathBuf, std::io::Error)> {
    let mut staged = Vec::new();
    for (offset, chunk) in bytes.chunks(MAX_RAW_OUTPUT_ARTIFACT_BYTES).enumerate() {
        let index = first_index + offset as u32;
        let start = canonical_start + offset as u64 * MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64;
        let path = staged_logical_segment_path(owner, index);
        if let Err(err) = write_staged_logical_segment_blocking(&path, chunk) {
            let _ = std::fs::remove_file(&path);
            remove_staged_logical_segments_blocking(&staged);
            return Err((canonical_start, path, err));
        }
        staged.push(StagedLogicalSegment {
            index,
            range: CanonicalByteRange::new(start, start + chunk.len() as u64),
            path,
            shared: false,
        });
    }
    if bytes.is_empty() && first_index == 0 {
        let path = staged_logical_segment_path(owner, 0);
        if let Err(err) = write_staged_logical_segment_blocking(&path, &[]) {
            let _ = std::fs::remove_file(&path);
            return Err((canonical_start, path, err));
        }
        staged.push(StagedLogicalSegment {
            index: 0,
            range: CanonicalByteRange::new(canonical_start, canonical_start),
            path,
            shared: false,
        });
    }
    Ok(staged)
}

fn retained_staged_segment(
    segment: &StagedLogicalSegment,
    retained_bytes: u64,
) -> Option<LogicalArtifactSegment> {
    if segment.index != 0 && segment.range.start >= retained_bytes && !segment.range.is_empty() {
        return None;
    }
    Some(LogicalArtifactSegment {
        index: segment.index,
        range: CanonicalByteRange::new(segment.range.start, segment.range.end.min(retained_bytes)),
    })
}

fn install_staged_logical_segments_blocking(
    final_path: &Path,
    staged: Vec<StagedLogicalSegment>,
    retained_bytes: u64,
) -> Result<Vec<LogicalArtifactSegment>, (u64, PathBuf, std::io::Error)> {
    // Every installed segment is rolled back on failure. Only the prefix
    // preceding this operation remains recoverable (zero for a new artifact).
    let retained_prefix = staged
        .first()
        .map_or(retained_bytes, |segment| segment.range.start);
    let mut installed: Vec<LogicalArtifactSegment> = Vec::new();
    for segment in staged {
        let Some(retained_segment) = retained_staged_segment(&segment, retained_bytes) else {
            match std::fs::remove_file(&segment.path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    for installed_segment in &installed {
                        let _ = std::fs::remove_file(logical_segment_path(final_path, installed_segment.index));
                    }
                    return Err((retained_prefix, segment.path, error));
                }
            }
            continue;
        };
        let end = retained_segment.range.end;
        if end < segment.range.end && segment.shared {
            // Quota truncation must never mutate a shared immutable inode.
            // Detach only this invocation's staged link before writing its prefix.
            let detached = (|| -> std::io::Result<()> {
                let (file, _) = open_regular_artifact(&segment.path)
                    .map_err(|error| std::io::Error::other(error.for_model()))?;
                let mut bytes = Vec::new();
                file.take(end - segment.range.start).read_to_end(&mut bytes)?;
                std::fs::remove_file(&segment.path)?;
                write_staged_logical_segment_blocking(&segment.path, &bytes)
            })();
            if let Err(error) = detached {
                for installed_segment in &installed {
                    let _ = std::fs::remove_file(logical_segment_path(final_path, installed_segment.index));
                }
                return Err((retained_prefix, segment.path, error));
            }
        }
        if end < segment.range.end && !segment.shared {
            match std::fs::OpenOptions::new().write(true).open(&segment.path) {
                Ok(file) => {
                    if let Err(err) = file.set_len(end.saturating_sub(segment.range.start)) {
                        for installed_segment in &installed {
                            let _ = std::fs::remove_file(logical_segment_path(
                                final_path,
                                installed_segment.index,
                            ));
                        }
                        return Err((retained_prefix, segment.path, err));
                    }
                    if let Err(err) = file.sync_all() {
                        for installed_segment in &installed {
                            let _ = std::fs::remove_file(logical_segment_path(
                                final_path,
                                installed_segment.index,
                            ));
                        }
                        return Err((retained_prefix, segment.path, err));
                    }
                }
                Err(err) => {
                    for installed_segment in &installed {
                        let _ = std::fs::remove_file(logical_segment_path(
                            final_path,
                            installed_segment.index,
                        ));
                    }
                    return Err((retained_prefix, segment.path, err));
                }
            }
        }
        let destination = logical_segment_path(final_path, segment.index);
        #[cfg(windows)]
        let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(&destination);
        if let Err(err) = std::fs::rename(&segment.path, &destination) {
            for installed_segment in &installed {
                let _ =
                    std::fs::remove_file(logical_segment_path(final_path, installed_segment.index));
            }
            return Err((retained_prefix, segment.path, err));
        }
        installed.push(retained_segment);
    }
    if let Err(err) = sync_parent_directory(final_path) {
        for installed_segment in &installed {
            let _ = std::fs::remove_file(logical_segment_path(final_path, installed_segment.index));
        }
        return Err((retained_prefix, final_path.to_path_buf(), err));
    }
    Ok(installed)
}

fn logical_artifact_family_exists(path: &Path) -> std::io::Result<bool> {
    let Some(directory) = path.parent() else {
        return Ok(false);
    };
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    #[cfg(windows)]
    {
        let mut occupied = false;
        match visit_windows_artifact_family(directory, stem, |_, _| { occupied = true; Ok(()) }) {
            Ok(true) => return Ok(occupied),
            Ok(false) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    let prefix = format!("{stem}.");
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let name = entry?.file_name();
        if name.to_string_lossy().starts_with(&prefix) {
            return Ok(true);
        }
    }
    Ok(false)
}

// The legacy dense format is retained for compatibility, but it must never
// allocate an unbounded second representation of a newline-dense result.
const MAX_CANONICAL_LINE_OFFSETS: usize = 1024 * 1024;
const MAX_CANONICAL_METADATA_BYTES: u64 = 32 * 1024 * 1024;

fn canonical_line_count(bytes: &[u8]) -> Result<usize, ReadToolOutputError> {
    let count = 1 + bytes
        .iter()
        .take(bytes.len().saturating_sub(1))
        .filter(|byte| **byte == b'\n')
        .take(MAX_CANONICAL_LINE_OFFSETS)
        .count();
    if count > MAX_CANONICAL_LINE_OFFSETS {
        return Err(ReadToolOutputError::Io(
            "artifact line index exceeds its bounded representation; exact capture unavailable"
                .into(),
        ));
    }
    Ok(count)
}

// The detached storage owner needs canonical bytes and recovery addresses, not
// the producer's JSON DOM. Keep that DOM with the projection owner only.
fn canonical_staged_len(canonical: &CanonicalToolResult) -> usize {
    canonical.bytes.len().min(
        MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
            .min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL)
            .min(canonical.exact_bytes) as usize,
    )
}

async fn canonical_storage_snapshot(canonical: &CanonicalToolResult) -> CanonicalToolResult {
    let retained = &canonical.bytes[..canonical_staged_len(canonical)];
    let mut bytes = Vec::with_capacity(retained.len());
    // The producer still owns its borrowed projection bytes; copy only the
    // retainable prefix and keep the executor responsive during large copies.
    for chunk in retained.chunks(4 * 1024 * 1024) {
        if !bytes.is_empty() {
            tokio::task::yield_now().await;
        }
        bytes.extend_from_slice(chunk);
    }
    CanonicalToolResult {
        kind: canonical.kind,
        bytes,
        value: None,
        sha256: canonical.sha256.clone(),
        exact_bytes: canonical.exact_bytes,
        approximate_tokens: canonical.approximate_tokens,
        complete: canonical.complete,
        unavailable_ranges: canonical.unavailable_ranges.clone(),
        json_pointers: canonical.json_pointers.clone(),
        sections: canonical.sections.clone(),
    }
}

#[derive(Debug)]
struct CanonicalMetadataBudget {
    invariant_bytes: u64,
    line_count: Option<usize>,
}

impl CanonicalMetadataBudget {
    fn new(canonical: &CanonicalToolResult) -> Result<Self, String> {
        let line_count = canonical_line_count(&canonical.bytes).ok();
        let invariant_bytes = canonical_invariant_metadata_bytes(canonical, line_count.unwrap_or(0))?;
        Ok(Self { invariant_bytes, line_count })
    }

    fn for_segments(&self, segments: usize) -> Result<u64, String> {
        let bytes = self.invariant_bytes.saturating_add((segments as u64).saturating_mul(256));
        if bytes > MAX_CANONICAL_METADATA_BYTES {
            return Err("artifact metadata exceeds its bounded representation".into());
        }
        Ok(bytes)
    }

    fn staged_end(&self, staged_len: usize, existing_bytes: Option<u64>) -> Result<usize, String> {
        let start = existing_bytes.unwrap_or_default();
        let count = (staged_len as u64)
            .saturating_sub(start)
            .div_ceil(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64)
            .max(u64::from(existing_bytes.is_none()));
        let budget = self.for_segments(count as usize)?;
        let ceiling = MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD.min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL);
        Ok((staged_len as u64)
            .min(start.saturating_add(ceiling.saturating_sub(budget))) as usize)
    }

    fn line_starts(&self, retained: &[u8], canonical_len: usize) -> Vec<u64> {
        // Every retained body is a prefix of the immutable admitted bytes, so
        // its line count cannot exceed the bounded count already computed.
        self.line_count.map_or_else(Vec::new, |count| {
            let capacity = if retained.len() == canonical_len { count } else { 1 };
            canonical_line_starts_with_capacity(retained, capacity)
        })
    }
}


fn canonical_invariant_metadata_bytes(
    canonical: &CanonicalToolResult,
    lines: usize,
) -> Result<u64, String> {
    struct Counter(u64);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len() as u64);
            if self.0 > MAX_CANONICAL_METADATA_BYTES {
                return Err(std::io::Error::other(
                    "artifact metadata exceeds its bounded representation",
                ));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // A newline-dense result is stored without a dense line index, so only an
    // index that will be stored is budgeted; its bytes remain retainable.
    let mut bytes = Counter(4096 + 256 + lines as u64 * 21);
    serde_json::to_writer(&mut bytes, &canonical.json_pointers)
        .map_err(|error| error.to_string())?;
    serde_json::to_writer(&mut bytes, &canonical.sections).map_err(|error| error.to_string())?;
    serde_json::to_writer(&mut bytes, &canonical.unavailable_ranges)
        .map_err(|error| error.to_string())?;
    Ok(bytes.0)
}

fn canonical_line_starts(bytes: &[u8]) -> Result<Vec<u64>, ReadToolOutputError> {
    Ok(canonical_line_starts_with_capacity(bytes, canonical_line_count(bytes)?))
}

fn canonical_line_starts_with_capacity(bytes: &[u8], capacity: usize) -> Vec<u64> {
    let mut starts = Vec::with_capacity(capacity);
    starts.push(0);
    starts.extend(
        bytes
            .iter()
            .enumerate()
            .filter_map(|(index, byte)| (*byte == b'\n').then_some(index as u64 + 1))
            .filter(|offset| *offset < bytes.len() as u64),
    );
    starts
}


fn response_fits_recovery_token_ceiling(value: &impl Serialize, token_ceiling: usize) -> bool {
    serde_json::to_string(value)
        .is_ok_and(|rendered| !approx_token_count_exceeds(&rendered, token_ceiling))
}

fn response_fits_recovery_retry_avoidance_ceiling(
    value: &impl Serialize,
    token_ceiling: usize,
) -> bool {
    response_fits_recovery_token_ceiling(
        value,
        token_ceiling.saturating_add(RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN),
    )
}

// Like recovery continuation accounting, combine serialized, independently
// delimited fragments before rounding. This state belongs only to one selection.
struct SelectorResponseCost {
    envelopes: [TokenCountEstimate; 2],
    results: TokenCountEstimate,
    parts: Vec<SelectorPartCost>,
}

#[derive(Clone, Copy)]
struct SelectorPartCost {
    serialized: TokenCountEstimate,
    successful: bool,
    complete: bool,
}

#[expect(
    clippy::expect_used,
    reason = "typed selector values have infallible JSON serialization"
)]
fn selector_serialized_cost(value: &ToolOutputSelectorResult) -> SelectorPartCost {
    // These typed JSON values contain no fallible map keys or custom payloads.
    SelectorPartCost {
        serialized: TokenCountEstimate::new(
            &serde_json::to_string(value).expect("selector value serializes"),
        ),
        successful: value.status == ToolOutputSelectorStatus::Ok,
        complete: value.complete,
    }
}

impl SelectorResponseCost {
    #[expect(
        clippy::expect_used,
        reason = "empty-result envelopes serialize only strings, integer ranges, booleans and a fixed status enum to an in-memory string; fallback costs could admit oversized output"
    )]
    fn new(metadata: &LogicalArtifactMetadata, previous: &[ToolOutputSelectorResult]) -> Self {
        let mut envelope = ReadToolOutputResult {
            artifact_id: metadata.artifact_id.clone(),
            canonical_sha256: metadata.canonical_sha256.clone(),
            canonical_bytes: metadata.canonical_bytes,
            retained_bytes: metadata.retained_bytes,
            capture_complete: metadata.capture_complete,
            complete: false,
            unavailable_ranges: metadata.unavailable_ranges.clone(),
            results: Vec::new(),
        };
        let incomplete = TokenCountEstimate::new(
            &serde_json::to_string(&envelope).expect("envelope serializes"),
        );
        envelope.complete = true;
        let mut cost = Self {
            envelopes: [
                incomplete,
                TokenCountEstimate::new(
                    &serde_json::to_string(&envelope).expect("envelope serializes"),
                ),
            ],
            results: TokenCountEstimate::default(),
            parts: Vec::with_capacity(previous.len()),
        };
        for result in previous {
            cost.push(selector_serialized_cost(result));
        }
        cost
    }

    fn size(&self, complete: bool) -> TokenCountEstimate {
        self.envelope(complete, None).add_delimited(self.results)
    }

    fn envelope(&self, complete: bool, next: Option<SelectorPartCost>) -> TokenCountEstimate {
        let mut parts = self.parts.iter().copied().chain(next);
        let any_success = parts.clone().any(|part| part.successful);
        let all_complete = parts.all(|part| part.successful && part.complete);
        let status = if complete && any_success && all_complete {
            "\"complete\""
        } else if any_success {
            "\"partial\""
        } else {
            "\"failed\""
        };
        // Empty-result envelopes serialize selection_status as "failed".
        self.envelopes[usize::from(complete)]
            .subtract_delimited(TokenCountEstimate::new("\"failed\""))
            .add_delimited(TokenCountEstimate::new(status))
    }

    fn with_next(&self, next: SelectorPartCost, complete: bool) -> TokenCountEstimate {
        self.envelope(complete, Some(next))
            .add_delimited(self.results)
            .add_delimited(next.serialized)
            .add_delimited(TokenCountEstimate::new(if self.parts.is_empty() {
                ""
            } else {
                ","
            }))
    }

    fn push(&mut self, next: SelectorPartCost) {
        if !self.parts.is_empty() {
            self.results = self.results.add_delimited(TokenCountEstimate::new(","));
        }
        self.results = self.results.add_delimited(next.serialized);
        self.parts.push(next);
    }

    fn replace(&mut self, index: usize, next: SelectorPartCost) {
        self.results = self
            .results
            .subtract_delimited(self.parts[index].serialized)
            .add_delimited(next.serialized);
        self.parts[index] = next;
    }
}

fn successful_byte_selector_result(
    range: CanonicalByteRange,
    bytes: &[u8],
) -> ToolOutputSelectorResult {
    let (text, data_base64) = match std::str::from_utf8(bytes) {
        Ok(text) => (Some(text.to_string()), None),
        Err(_) => (None, Some(BASE64_STANDARD.encode(bytes))),
    };
    ToolOutputSelectorResult {
        selector: ToolOutputSelector::Bytes {
            start: range.start,
            end: range.end,
        },
        status: ToolOutputSelectorStatus::Ok,
        complete: true,
        exact_bytes: Some(range.len()),
        canonical_range: Some(range),
        text,
        value: None,
        data_base64,
        subdivision_plan: None,
        child_selectors: Vec::new(),
        continuation: None,
        message: None,
    }
}

/// Largest prefix of `range` whose own response fits, measured on the bytes
/// that would actually be returned.
///
/// Sizing against a synthetic buffer cannot work: NUL renders as `\u0000`, so a
/// zero-filled probe overstates the cost about sixfold and advertises chunks a
/// fraction of the size that fits, while representative letters would
/// understate escape-heavy content and advertise chunks that do not. Only the
/// real prefix answers the question being asked.
///
/// The returned length is char-boundary aligned so the advertised continuation
/// is a readable fragment rather than a split code point.
fn largest_fitting_byte_prefix(
    artifact_id: &str,
    canonical_bytes: u64,
    range: CanonicalByteRange,
    snapshot: &[u8],
    token_ceiling: usize,
) -> u64 {
    if range.is_empty() {
        return 0;
    }
    // Binary snapshots may consist entirely of UTF-8 continuation-byte values.
    // Validate once, not once per sizing probe, before imposing text boundaries.
    let text = snapshot
        .get(range.start as usize..range.end as usize)
        .and_then(|bytes| std::str::from_utf8(bytes).ok());
    largest_fitting_byte_prefix_with_text(artifact_id, canonical_bytes, range, snapshot, token_ceiling, text)
}

fn largest_fitting_byte_prefix_with_text(
    artifact_id: &str,
    canonical_bytes: u64,
    range: CanonicalByteRange,
    snapshot: &[u8],
    token_ceiling: usize,
    text: Option<&str>,
) -> u64 {
    let align = |length: u64| match text {
        Some(text) => align_to_char_boundary(text, length),
        None => length,
    };
    let prefix_bytes = |candidate_bytes: u64| -> &[u8] {
        let start = range.start as usize;
        let end = start
            .saturating_add(candidate_bytes as usize)
            .min(snapshot.len());
        snapshot.get(start..end).unwrap_or_default()
    };
    let fits = |candidate_bytes: u64| {
        // Measure the same readable bytes we will deliver. A probe ending
        // inside a code point is serialized as base64, whose token cost can
        // differ from the text produced after boundary alignment.
        let candidate_bytes = align(candidate_bytes);
        let candidate_range = CanonicalByteRange::new(range.start, range.start + candidate_bytes);
        let result = ReadToolOutputResult {
            artifact_id: artifact_id.to_string(),
            canonical_sha256: "0".repeat(64),
            canonical_bytes,
            retained_bytes: canonical_bytes,
            capture_complete: true,
            complete: true,
            unavailable_ranges: Vec::new(),
            results: vec![successful_byte_selector_result(
                candidate_range,
                prefix_bytes(candidate_bytes),
            )],
        };
        response_fits_recovery_token_ceiling(&result, token_ceiling)
    };
    let mut best = text
        .and_then(|value| value.chars().next())
        .map_or(1, |ch| ch.len_utf8() as u64);
    if best > range.len() || !fits(best) {
        return 0;
    }
    let mut first_failure = range.len();
    while best < range.len() {
        let candidate = best.saturating_mul(2).min(range.len());
        if fits(candidate) {
            best = candidate;
            if candidate == range.len() {
                return align(candidate);
            }
        } else {
            first_failure = candidate;
            break;
        }
    }
    let mut low = best.saturating_add(1);
    let mut high = first_failure.saturating_sub(1);
    while low <= high {
        let middle = low + (high - low) / 2;
        if fits(middle) {
            best = middle;
            low = middle.saturating_add(1);
        } else {
            high = middle.saturating_sub(1);
        }
    }
    align(best)
}

/// Shrinks a validated text prefix until it ends on a UTF-8 char boundary.
fn align_to_char_boundary(text: &str, length: u64) -> u64 {
    let mut length = (length as usize).min(text.len());
    while length > 0 && !text.is_char_boundary(length) {
        length -= 1;
    }
    length as u64
}

/// Persists one canonical result as one logical artifact. Physical segment
/// files and the metadata sidecar are private implementation details and never
/// receive independent IDs.
pub async fn create_canonical_output_artifact(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
) -> CanonicalOutputArtifact {
    create_canonical_output_artifact_with_id(
        codex_home,
        thread_id,
        canonical,
        ToolOutputArtifactId::new(),
    )
    .await
}

pub async fn create_canonical_output_artifact_with_id(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
    id: ToolOutputArtifactId,
) -> CanonicalOutputArtifact {
    create_canonical_output_artifact_inner(codex_home, thread_id, canonical, id, None).await
}

/// The artifact owner, not a runtime cell, retains admission and failure state.
/// Reads stay thread-scoped and never wait for a stalled storage dependency.
pub fn reserve_canonical_retention(
    home: &Path,
    thread_id: &str,
    id: ToolOutputArtifactId,
) -> PendingCanonicalRetention {
    let path = home.join("tool-output").join(thread_id).join(format!("{id}.log"));
    let mut registry = lock_canonical_retention_registry();
    let owner = uuid::Uuid::now_v7();
    let pending = registry
        .pending_canonical
        .entry(path.clone())
        .or_insert(CanonicalRetentionOwners { newest: owner, in_flight: 0 });
    pending.newest = owner;
    pending.in_flight += 1;
    PendingCanonicalRetention { path, owner, settled: false }
}

pub struct PendingCanonicalRetention {
    path: PathBuf,
    owner: uuid::Uuid,
    settled: bool,
}

impl PendingCanonicalRetention {
    pub fn settle(mut self, artifact: &CanonicalOutputArtifact) {
        let failure = (!artifact.complete).then(|| {
            artifact.error.clone().unwrap_or_else(|| "canonical retention incomplete".into())
        });
        self.finish(failure);
        self.settled = true;
    }

    fn finish(&self, failure: Option<String>) {
        let mut registry = lock_canonical_retention_registry();
        let Some(pending) = registry.pending_canonical.get_mut(&self.path) else {
            return;
        };
        // Until all writers leave, a reader cannot treat absence as expiry.
        // A superseded owner's late failure cannot mask a newer success.
        let newest = pending.newest == self.owner;
        pending.in_flight -= 1;
        if pending.in_flight == 0 {
            registry.pending_canonical.remove(&self.path);
        }
        if newest {
            if let Some(error) = failure {
                registry.failed_canonical.insert(self.path.clone(), error);
                // Failed capabilities have bounded retention, like stored artifacts.
                while registry.failed_canonical.len() > 4_096 {
                    registry.failed_canonical.pop_first();
                }
            } else {
                registry.failed_canonical.remove(&self.path);
            }
        }
    }
}

fn observe_canonical_retention(path: &Path) -> Result<Option<ReadToolOutputError>, ReadToolOutputError> {
    let registry = lock_canonical_retention_registry();
    if registry.pending_canonical.contains_key(path) {
        return Err(ReadToolOutputError::StillWriting);
    }
    Ok(registry.failed_canonical.get(path).map(|error| ReadToolOutputError::Io(format!(
        "canonical retention failed: {error}; do not replay effects"
    ))))
}

fn read_with_canonical_retention_failure<T>(
    result: Result<T, ReadToolOutputError>,
    failure: Option<ReadToolOutputError>,
    is_committed: impl FnOnce(&T) -> bool,
) -> Result<T, ReadToolOutputError> {
    // A failed duplicate create is not evidence that an already committed,
    // authenticated logical generation was lost. Do not fall through to an
    // unattached raw capture or treat absence as a successful read.
    match (result, failure) {
        (Ok(snapshot), Some(error)) if !is_committed(&snapshot) => Err(error),
        (Err(ReadToolOutputError::Expired), Some(error)) => Err(error),
        (result, _) => result,
    }
}

impl Drop for PendingCanonicalRetention {
    fn drop(&mut self) {
        if !self.settled {
            self.finish(Some(
                "canonical retention owner ended before settlement; do not replay effects".into(),
            ));
        }
    }
}

/// New history artifacts are protected in their creation transaction. Existing
/// artifacts still require independent on-disk verification before protection.
pub async fn create_tool_history_output_artifact(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
) -> CanonicalOutputArtifact {
    create_canonical_output_artifact_inner(
        codex_home,
        thread_id,
        canonical,
        ToolOutputArtifactId::new(),
        Some(ArtifactProtection::ToolHistory),
    )
    .await
}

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

async fn create_canonical_output_artifact_inner(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
    id: ToolOutputArtifactId,
    protection: Option<ArtifactProtection>,
) -> CanonicalOutputArtifact {
    create_canonical_output_artifact_with_backing((codex_home, thread_id), canonical, id, protection, None, false, std::future::ready).await
}


pub async fn create_source_snapshot_artifact_with_completion<F, Fut>(
    codex_home: &Path, thread_id: &str, canonical: &CanonicalToolResult,
    backing: Option<String>, completion: F,
) -> CanonicalOutputArtifact
where
    F: FnOnce(CanonicalOutputArtifact) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = CanonicalOutputArtifact> + Send + 'static,
{
    create_canonical_output_artifact_with_backing((codex_home, thread_id), canonical,
        ToolOutputArtifactId::new(), Some(ArtifactProtection::ToolHistory), backing, false, completion).await
}

async fn create_canonical_output_artifact_with_backing<F, Fut>(
    (codex_home, thread_id): (&Path, &str), canonical: &CanonicalToolResult,
    id: ToolOutputArtifactId, protection: Option<ArtifactProtection>, backing: Option<String>,
    require_vacant: bool,
    completion: F,
) -> CanonicalOutputArtifact
where
    F: FnOnce(CanonicalOutputArtifact) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = CanonicalOutputArtifact> + Send + 'static,
{
    let codex_home = codex_home.to_path_buf();
    let thread_id = thread_id.to_string();
    let exact_bytes = canonical.exact_bytes;
    let deadline = tokio::time::Instant::now() + ARTIFACT_STAGE_ADMISSION_WAIT;
    let stage_admission = match admit_artifact_stage(canonical, deadline).await {
        Ok(permit) => permit,
        Err(error) => {
            return CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
                error: Some(error),
            };
        }
    };
    let canonical = canonical_storage_snapshot(canonical).await;
    let (stage_admission, shared_slot) =
        match reserve_native_stage_slot(codex_home.clone(), stage_admission, deadline).await {
            Ok(admission) => admission,
            Err(error) => {
                return CanonicalOutputArtifact {
                    id: Some(id),
                    retained_bytes: 0,
                    complete: false,
                    unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
                    error: Some(error),
                };
            }
        };
    // The coordinator only transfers ownership between flat filesystem workers.
    // Each worker owns pending-path cleanup and, during commit, the retention permit.
    // Caller cancellation detaches the coordinator; runtime shutdown cannot drop a
    // permit or pending-path guard while its filesystem operation is still running.
    tokio::spawn(async move {
        let staged = tokio::task::spawn_blocking(move || {
            let mut staged = stage_create_canonical_output_artifact(
                codex_home,
                thread_id,
                canonical,
                id,
                shared_slot,
                backing,
            )?;
            staged._stage_owner._admission = Some(stage_admission);
            Ok(staged)
        })
        .await?;
        let staged = match staged {
            Ok(staged) => staged,
            Err(result) => return Ok(result),
        };
        let (artifact, admission) = commit_staged_canonical_output(staged, move |staged, permit, deadline| {
            commit_create_canonical_output_artifact(staged, permit, deadline, protection, require_vacant)
        }).await?;
        // A committed artifact no longer owns staging files, workspace or a
        // native slot. The detached coordinator still owns completion; its
        // history/receipt gate must not occupy the filesystem staging pool.
        drop(admission);
        Ok(completion(artifact).await)
    })
    .await
    .and_then(std::convert::identity)
    .unwrap_or_else(|error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
        error: Some(format!("canonical artifact worker failed: {error}")),
    })
}

fn stage_create_canonical_output_artifact(
    codex_home: PathBuf,
    thread_id: String,
    canonical: CanonicalToolResult,
    id: ToolOutputArtifactId,
    mut shared_slot: NativeStageSlot,
    backing: Option<String>,
) -> Result<StagedCanonicalOutput, CanonicalOutputArtifact> {
    let metadata_budget = CanonicalMetadataBudget::new(&canonical).map_err(|error| CanonicalOutputArtifact {
        id: None,
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
        error: Some(error),
    })?;
    let residency = artifact_residency_file(&codex_home, &thread_id, false)
        .map(Arc::new)
        .map_err(|error| CanonicalOutputArtifact {
            id: None,
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    metadata_budget.for_segments(0).map_err(|error| CanonicalOutputArtifact {
        id: None,
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
        error: Some(error),
    })?;
    let directory = codex_home.join("tool-output").join(thread_id);
    if let Err(err) = std::fs::create_dir_all(&directory) {
        return Err(CanonicalOutputArtifact {
            id: None,
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(format!("failed to create `{}`: {err}", directory.display())),
        });
    }
    let staged_end = metadata_budget
        .staged_end(canonical.bytes.len(), None)
        .map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes, &canonical.unavailable_ranges, 0,
            ),
            error: Some(error),
        })?;
    let staged_bytes = &canonical.bytes[..staged_end];
    let mut stage_owner =
        StageOwner::acquire(&directory, id, true).map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    shared_slot
        .record(&directory, id, stage_owner.tag)
        .map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    stage_owner._shared_slot = Some(shared_slot);
    let shared = if staged_end == canonical.bytes.len() {
        backing.as_deref().and_then(|backing| stage_shared_source_backing(&stage_owner, backing, &canonical))
    } else {
        None
    };
    let (staged_segments, base_lease) = if let Some((segments, lease)) = shared {
        (segments, Some(lease))
    } else { (match stage_logical_segments_blocking(&stage_owner, staged_bytes, 0, 0) {
        Ok(segments) => segments,
        Err((start, staged_path, err)) => {
            return Err(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: start,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(start, canonical.exact_bytes)],
                error: Some(format!(
                    "failed to stage `{}`: {err}",
                    staged_path.display()
                )),
            });
        }
    }, None) };

    let existing_bytes = None;
    let prepared = PreparedCanonicalCommit::new(
        &canonical, id, &metadata_budget, existing_bytes, &staged_segments, None,
    ).map_err(|error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: normalized_unavailable_ranges(
            canonical.exact_bytes, &canonical.unavailable_ranges, 0,
        ),
        error: Some(error),
    })?;
    Ok(StagedCanonicalOutput {
        directory,
        id,
        canonical,
        metadata_budget,
        existing_bytes,
        prepared,
        segments: staged_segments,
        base_lease,
        _residency: residency,
        _stage_owner: stage_owner,
    })
}

fn stage_shared_source_backing(owner: &StageOwner, backing: &str, canonical: &CanonicalToolResult) -> Option<(Vec<StagedLogicalSegment>, File)> {
    if !canonical.complete || canonical.bytes.len() > MAX_RAW_OUTPUT_ARTIFACT_BYTES { return None; }
    let id = backing.parse::<ToolOutputArtifactId>().ok()?;
    if id == owner.id { return None; }
    let source = owner.directory.join(format!("{id}.log"));
    let (metadata, bytes, lease) = load_logical_metadata_with_snapshot(&source, id).ok()?;
    if !metadata.capture_complete || !metadata.complete
        || metadata.canonical_bytes != canonical.exact_bytes
        || metadata.retained_bytes != canonical.exact_bytes
        || metadata.canonical_sha256 != canonical.sha256
        || !metadata.unavailable_ranges.is_empty()
        || metadata.segments.len() != 1 || metadata.segments[0].index != 0
        || metadata.segments[0].range != CanonicalByteRange::new(0, canonical.exact_bytes)
        || bytes.is_some()
    { return None; }
    let staged = staged_logical_segment_path(owner, 0);
    std::fs::hard_link(&source, &staged).ok()?;
    // Authenticate the installed link too: an external path replacement must
    // not substitute a different inode between validation and link creation.
    let valid = (|| {
        let (mut file, size) = open_regular_artifact(&staged).ok()?;
        if size != canonical.exact_bytes { return None; }
        // Compare/authenticate in a fixed slab, not two additional full blobs
        // outside the existing staging byte-admission budget.
        let mut buffer = [0u8; STREAMING_ARTIFACT_BUFFER_BYTES];
        let mut offset = 0usize;
        let mut digest = Sha256::new();
        loop {
            let count = file.read(&mut buffer).ok()?;
            if count == 0 { break; }
            if canonical.bytes.get(offset..offset.checked_add(count)?)? != &buffer[..count] { return None; }
            digest.update(&buffer[..count]); offset += count;
        }
        (offset == canonical.bytes.len() && hex::encode(digest.finalize()) == canonical.sha256).then_some(())
    })().is_some();
    if !valid { let _ = std::fs::remove_file(&staged); return None; }
    Some((vec![StagedLogicalSegment { index:0,
        range:CanonicalByteRange::new(0, canonical.exact_bytes), path:staged, shared:true }], lease))
}

fn commit_create_canonical_output_artifact(
    mut staged: StagedCanonicalOutput,
    process_permit: OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
    protection: Option<ArtifactProtection>,
    require_vacant: bool,
) -> Result<CanonicalOutputArtifact, Box<StagedCanonicalOutput>> {
    let directory = &staged.directory;
    let id = staged.id;
    let canonical = &staged.canonical;
    let metadata_budget = staged.prepared.budget;
    let root = tool_output_root_for_directory(directory);
    let lock_started = std::time::Instant::now();
    let retention_permit =
        retention_sweep_permit_blocking_with_deadline(&root, process_permit, Some(deadline));
    record_slow_artifact_commit_phase(&root, "shared_lock", lock_started);
    let _retention_permit = match retention_permit {
        Ok(permit) => permit,
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some(format!(
                    "failed to acquire canonical artifact retention lock: {error}"
                )),
            });
        }
    };
    let path = directory.join(format!("{id}.log"));
    if let Err(err) = reconcile_logical_artifact_transaction(&path) {
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(format!("failed to reconcile artifact transactions: {err}")),
        });
    }
    let collision = |error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
        error: Some(error),
    };
    let occupied = if require_vacant {
        logical_artifact_family_exists(&path)
    } else {
        // Every committed family has a base. A sidecar without a base is
        // also occupied, but must never be treated as a successful retry.
        let present = |path: &Path| match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        };
        present(&path).and_then(|has_base| {
            if has_base {
                Ok(true)
            } else if cfg!(windows) {
                // A failed publication can leave extra segments without the
                // base; they still occupy the fixed receipt identity.
                logical_artifact_family_exists(&path)
            } else {
                present(&logical_metadata_path(&path))
            }
        })
    };
    match occupied {
        Ok(false) => {}
        Ok(true) if require_vacant || protection.is_some() => {
            return Ok(collision("target artifact namespace is already occupied".into()));
        }
        Ok(true) => {
            // Fixed artifact IDs name an immutable receipt, not an overwrite
            // destination. Verify the established generation before returning
            // it, and do so before charging quota or starting a transaction.
            let (metadata, snapshot, _lease) = match load_logical_metadata_with_snapshot(&path, id) {
                Ok(value) => value,
                Err(error) => return Ok(collision(error.for_model())),
            };
            if snapshot.is_some()
                || metadata.version != LOGICAL_ARTIFACT_METADATA_VERSION
                || metadata.canonical_sha256 != canonical.sha256
                || metadata.canonical_bytes != canonical.exact_bytes
                || metadata.capture_complete != canonical.complete
                || metadata.canonical_kind != canonical.kind
                || canonical.json_pointers != metadata.json_pointers
                || metadata.sections != canonical.sections
            {
                return Ok(collision("fixed artifact ID already names different evidence".into()));
            }
            let stored = match load_validated_logical_snapshot(&path, &metadata) {
                Ok(stored) => stored,
                Err(error) => return Ok(collision(error.for_model())),
            };
            if !canonical.bytes.starts_with(&stored) {
                return Ok(collision("fixed artifact ID already names different retained bytes".into()));
            }
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: metadata.retained_bytes,
                complete: metadata.complete,
                unavailable_ranges: metadata.unavailable_ranges,
                error: None,
            });
        }
        Err(error) => return Ok(collision(format!("failed to inspect target artifact namespace: {error}"))),
    }
    // A complete source is protected in this same transaction, so it adds no
    // evictable cache bytes or entries. Do not scan every other thread (or
    // evict its cache) to reserve quota that this source will never consume.
    // Keep per-artifact bounds, admission, locks, rollback and marker durability.
    let protected_source = protection.is_some()
        && canonical.complete
        && canonical.unavailable_ranges.is_empty()
        && staged.prepared.complete
        && staged.prepared.digest_matches_canonical;
    if let Some(protection) = protection
        && !protected_source
    {
        return Ok(staged.failed(format!(
            "{} artifact is incomplete or has an invalid digest",
            protection.label(),
        )));
    }
    let retention_started = std::time::Instant::now();
    let usage = if protected_source {
        Ok(None)
    } else {
        enforce_retention_locked_blocking(
            directory,
            &path,
            staged.prepared.retained_bytes.saturating_add(metadata_budget),
            1,
        )
        .map(|usage| Some(usage.unwrap_or_else(|| retention_usage_locked_blocking(directory))))
    };
    record_slow_artifact_commit_phase(&root, "retention", retention_started);
    let usage = match usage {
        _ if !retention_shared_lock_held(&root) => Err("lost the canonical artifact retention lock"),
        other => other,
    };
    let usage = match usage {
        Ok(usage) => usage,
        Err(error) => {
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some(error.to_string()),
            });
        }
    };
    let available = usage.map_or(
        MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD.min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL),
        |usage| MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
            .saturating_sub(usage.thread_bytes)
            .min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL.saturating_sub(usage.global_bytes)),
    );
    if available < metadata_budget {
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some("artifact metadata does not fit the retained-family budget".into()),
        });
    }
    let retained_bytes = staged.prepared.retained_bytes
        .min(available.saturating_sub(metadata_budget));
    if retained_bytes < staged.prepared.retained_bytes {
        // Exact prefix digest, line offsets and sidecar bytes depend on the
        // selected length. Rebuild them outside both retention locks, then
        // check capacity again before installing anything.
        drop(_retention_permit);
        return staged.prepare_smaller(retained_bytes, deadline);
    }
    let retention_token = capture_retention_token(directory);
    let staged_segments = std::mem::take(&mut staged.segments);
    let PreparedCanonicalCommit {
        complete, unavailable_ranges, metadata_bytes, digest_matches_canonical, ..
    } = &mut staged.prepared;
    let complete = *complete;
    let digest_matches_canonical = *digest_matches_canonical;
    let unavailable_ranges = std::mem::take(unavailable_ranges);
    if let Err(err) = begin_logical_artifact_transaction(&path, false) {
        reject_stale_delta(&retention_token);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(format!("failed to begin artifact transaction: {err}")),
        });
    }
    match install_staged_logical_segments_blocking(&path, staged_segments, retained_bytes) {
        Ok(_) => {}
        Err((start, staged_path, err)) => {
            rollback_logical_artifact_creation(&retention_token, &path);
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: start,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(start, canonical.exact_bytes)],
                error: Some(format!(
                    "failed to install staged artifact segment `{}`: {err}",
                    staged_path.display()
                )),
            });
        }
    }

    staged._stage_owner.pending_segments_installed = true;
    if let Err(err) = write_bytes_atomically(&logical_metadata_path(&path), metadata_bytes) {
        rollback_logical_artifact_creation(&retention_token, &path);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(format!("failed to write artifact metadata: {err}")),
        });
    }
    // The installed segments are the bytes this worker just wrote and synced.
    // Do not reacquire the global lock and read/hash them again for protection.
    // Publish the marker only for a complete, internally consistent receipt.
    if let Some(protection) = protection {
        let protected = if complete
            && canonical.complete
            && unavailable_ranges.is_empty()
            && digest_matches_canonical
        {
            create_new_protection_marker(&protection.path(&path), protection.marker_bytes())
        } else {
            Err(std::io::Error::other(format!(
                "{} artifact is incomplete or has an invalid digest",
                protection.label(),
            )))
        };
        if let Err(err) = protected {
            rollback_logical_artifact_creation(&retention_token, &path);
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some(format!("failed to protect new {} artifact: {err}", protection.label())),
            });
        }
    }
    if let Err(err) = finish_logical_artifact_transaction(&path) {
        reject_stale_delta(&retention_token);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes,
            complete: false,
            unavailable_ranges,
            error: Some(format!("failed to commit artifact transaction: {err}")),
        });
    }
    // Segment and sidecar sizes are known from this transaction; a directory
    // scan would only rediscover them while holding the machine-wide lock.
    let disk_bytes = retained_bytes.saturating_add(metadata_bytes.len() as u64);
    match artifact_retention_record_with_bytes_blocking(&path, disk_bytes) {
        Ok(Some(record)) => {
            publish_known_record(&retention_token, record)
        }
        Ok(None) => publish_known_remove(
            &retention_token,
            &path,
            false,
        ),
        Err(_) => reject_stale_delta(&retention_token),
    }
    Ok(CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes,
        complete,
        unavailable_ranges,
        error: None,
    })
}

/// Upgrades an existing exact raw-output artifact into the canonical logical
/// artifact without allocating another ID. The first segment stays the legacy
/// `.log`; additional segments and metadata remain private to that ID.
pub async fn attach_canonical_output_artifact(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    canonical: &CanonicalToolResult,
) -> CanonicalOutputArtifact {
    let codex_home = codex_home.to_path_buf();
    let thread_id = thread_id.to_string();
    let artifact_id = artifact_id.to_string();
    let id = artifact_id.parse::<ToolOutputArtifactId>().ok();
    let exact_bytes = canonical.exact_bytes;
    let deadline = tokio::time::Instant::now() + ARTIFACT_STAGE_ADMISSION_WAIT;
    let stage_admission = match admit_artifact_stage(canonical, deadline).await {
        Ok(permit) => permit,
        Err(error) => {
            return CanonicalOutputArtifact {
                id,
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
                error: Some(error),
            };
        }
    };
    let canonical = canonical_storage_snapshot(canonical).await;
    // The coordinator only transfers ownership between flat filesystem workers.
    // Each worker owns pending-path cleanup and, during commit, the retention permit.
    // Caller cancellation detaches the coordinator; runtime shutdown cannot drop a
    // permit or pending-path guard while its filesystem operation is still running.
    tokio::spawn(async move {
        let staged = tokio::task::spawn_blocking(move || {
            let mut staged = stage_attach_canonical_output_artifact(
                codex_home,
                thread_id,
                artifact_id,
                canonical,
                deadline,
            )?;
            staged._stage_owner._admission = Some(stage_admission);
            Ok(staged)
        })
        .await?;
        let staged = match staged {
            Ok(staged) => staged,
            Err(result) => return Ok(result),
        };
        commit_staged_canonical_output(staged, commit_attach_canonical_output_artifact)
            .await
            .map(|(artifact, _admission)| artifact)
    })
    .await
    .and_then(std::convert::identity)
    .unwrap_or_else(|error| CanonicalOutputArtifact {
        id,
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
        error: Some(format!(
            "canonical artifact attachment worker failed: {error}"
        )),
    })
}

fn stage_attach_canonical_output_artifact(
    codex_home: PathBuf,
    thread_id: String,
    artifact_id: String,
    canonical: CanonicalToolResult,
    deadline: tokio::time::Instant,
) -> Result<StagedCanonicalOutput, CanonicalOutputArtifact> {
    let residency = artifact_residency_file(&codex_home, &thread_id, false)
        .map(Arc::new)
        .map_err(|error| CanonicalOutputArtifact {
            id: None,
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    let id = match artifact_id.parse::<ToolOutputArtifactId>() {
        Ok(id) if id.to_string() == artifact_id => id,
        _ => {
            return Err(CanonicalOutputArtifact {
                id: None,
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some("existing artifact ID is invalid".to_string()),
            });
        }
    };
    let directory = codex_home.join("tool-output").join(thread_id);
    let path = directory.join(format!("{id}.log"));
    // A hash match alone does not authorize replacing already-advertised
    // section or JSON-pointer addresses (for example with a later plain file read). Let the
    // producer allocate a new artifact rather than invalidate old recovery.
    let (mut metadata, existing_snapshot, base_lease) =
        load_logical_metadata_with_snapshot(&path, id).map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.for_model()),
        })?;
    // Raw payloads derive recovery addresses from their authenticated snapshot
    // rather than a logical sidecar.
    if let Some(bytes) = &existing_snapshot {
        metadata.json_pointers = CanonicalJsonIndex::from_wire_map(
            raw_json_pointer_index(bytes).unwrap_or_default(),
        );
        if !metadata.json_pointers.is_empty() {
            metadata.canonical_kind = CanonicalToolResultKind::Json;
        }
    }
    if (!metadata.sections.is_empty() && metadata.sections != canonical.sections)
        || metadata
            .json_pointers
            .wire_entries()
            .is_some_and(|entries| entries.iter().any(|(pointer, address)| {
                !canonical.json_pointers.matches_address(pointer, address)
            }))
    {
        return Err(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: metadata.retained_bytes,
            complete: false,
            unavailable_ranges: Vec::new(),
            error: Some("existing artifact has incompatible recovery addresses".to_string()),
        });
    }
    if metadata.capture_complete
        && metadata.complete
        && canonical.complete
        && canonical.unavailable_ranges.is_empty()
        && metadata.canonical_bytes == canonical.exact_bytes
        && metadata.canonical_sha256 == canonical.sha256
        && metadata.canonical_kind == canonical.kind
        && metadata.sections == canonical.sections
        && canonical.json_pointers == metadata.json_pointers
    {
        // The family lease pins the metadata and all segments. An exact
        // reattachment needs no staging writes or retention admission.
        let bytes_match = |bytes: &[u8]| {
            if bytes == canonical.bytes.as_slice() {
                Ok(())
            } else {
                Err(ReadToolOutputError::Io("existing artifact bytes changed".into()))
            }
        };
        let validated = match &existing_snapshot {
            Some(bytes) => bytes_match(bytes),
            None => load_validated_logical_snapshot(&path, &metadata)
                .and_then(|bytes| bytes_match(&bytes)),
        };
        let error = validated.err().map(|error| error.for_model());
        // The early-result arm also carries an authenticated no-op.
        return Err(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: metadata.retained_bytes,
            complete: error.is_none(),
            unavailable_ranges: metadata.unavailable_ranges,
            error,
        });
    }
    let existing = if let Some(existing) = existing_snapshot {
        existing
    } else {
        let mut existing = Vec::new();
        (&base_lease)
            .take(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64 + 1)
            .read_to_end(&mut existing)
            .map_err(|err| CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some(format!("failed to read existing artifact: {err}")),
            })?;
        existing
    };
    let expected_prefix =
        &canonical.bytes[..canonical.bytes.len().min(MAX_RAW_OUTPUT_ARTIFACT_BYTES)];
    if existing != expected_prefix {
        return Err(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing.len() as u64,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(
                existing.len() as u64,
                canonical.exact_bytes,
            )],
            error: Some("existing artifact does not match the canonical byte prefix".to_string()),
        });
    }
    let metadata_budget = CanonicalMetadataBudget::new(&canonical).map_err(|error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes: existing.len() as u64,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
        error: Some(error),
    })?;
    let retained_bytes = existing.len() as u64;
    let existing_bytes = Some(retained_bytes);
    let staged_end = metadata_budget
        .staged_end(canonical.bytes.len(), existing_bytes)
        .map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing.len() as u64,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes, &canonical.unavailable_ranges, existing.len() as u64,
            ),
            error: Some(error),
        })?;
    // An exact reattachment has already returned, so only writes compete with
    // staging in another process or recover a previous native slot generation.
    let mut shared_slot =
        acquire_native_stage_slot_blocking(&codex_home, deadline).map_err(|error| {
            CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: existing.len() as u64,
                complete: false,
                unavailable_ranges: normalized_unavailable_ranges(
                    canonical.exact_bytes,
                    &canonical.unavailable_ranges,
                    existing.len() as u64,
                ),
                error: Some(error.to_string()),
            }
        })?;
    let staged_additional = &canonical.bytes[existing.len()..staged_end];
    let mut stage_owner =
        StageOwner::acquire(&directory, id, true).map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing.len() as u64,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    shared_slot
        .record(&directory, id, stage_owner.tag)
        .map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing.len() as u64,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    stage_owner._shared_slot = Some(shared_slot);
    let staged_segments = match stage_logical_segments_blocking(
        &stage_owner,
        staged_additional,
        existing.len() as u64,
        1,
    ) {
        Ok(segments) => segments,
        Err((start, staged_path, err)) => {
            return Err(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: start,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(start, canonical.exact_bytes)],
                error: Some(format!(
                    "failed to stage artifact segment `{}`: {err}",
                    staged_path.display()
                )),
            });
        }
    };
    let prepared = PreparedCanonicalCommit::new(
        &canonical, id, &metadata_budget, existing_bytes, &staged_segments, None,
    ).map_err(|error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes,
        complete: false,
        unavailable_ranges: normalized_unavailable_ranges(
            canonical.exact_bytes, &canonical.unavailable_ranges, retained_bytes,
        ),
        error: Some(error),
    })?;
    Ok(StagedCanonicalOutput {
        directory,
        id,
        canonical,
        metadata_budget,
        existing_bytes,
        prepared,
        segments: staged_segments,
        base_lease: Some(base_lease),
        _residency: residency,
        _stage_owner: stage_owner,
    })
}

fn commit_attach_canonical_output_artifact(
    mut staged: StagedCanonicalOutput,
    process_permit: OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
) -> Result<CanonicalOutputArtifact, Box<StagedCanonicalOutput>> {
    let directory = &staged.directory;
    let id = staged.id;
    let canonical = &staged.canonical;
    let existing_bytes = staged.existing_bytes.unwrap_or_default();
    let metadata_budget = staged.prepared.budget;
    let root = tool_output_root_for_directory(directory);
    let lock_started = std::time::Instant::now();
    let retention_permit =
        retention_sweep_permit_blocking_with_deadline(&root, process_permit, Some(deadline));
    record_slow_artifact_commit_phase(&root, "shared_lock", lock_started);
    let _retention_permit = match retention_permit {
        Ok(permit) => permit,
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: existing_bytes,
                complete: false,
                unavailable_ranges: normalized_unavailable_ranges(
                    canonical.exact_bytes,
                    &canonical.unavailable_ranges,
                    existing_bytes,
                ),
                error: Some(format!(
                    "failed to acquire canonical artifact retention lock: {error}"
                )),
            });
        }
    };
    let path = directory.join(format!("{id}.log"));
    if let Err(err) = reconcile_logical_artifact_transaction(&path) {
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing_bytes,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes,
                &canonical.unavailable_ranges,
                existing_bytes,
            ),
            error: Some(format!("failed to reconcile artifact transactions: {err}")),
        });
    }
    let retention_started = std::time::Instant::now();
    let usage = enforce_retention_locked_blocking(
        directory,
        &path,
        staged.prepared.retained_bytes.saturating_sub(existing_bytes)
            .saturating_add(metadata_budget),
        0,
    )
    .map(|usage| usage.unwrap_or_else(|| retention_usage_locked_blocking(directory)));
    record_slow_artifact_commit_phase(&root, "retention", retention_started);
    let usage = match usage {
        _ if !retention_shared_lock_held(&root) => Err("lost the canonical artifact retention lock"),
        other => other,
    };
    let usage = match usage {
        Ok(usage) => usage,
        Err(error) => {
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: existing_bytes,
                complete: false,
                unavailable_ranges: normalized_unavailable_ranges(
                    canonical.exact_bytes,
                    &canonical.unavailable_ranges,
                    existing_bytes,
                ),
                error: Some(error.to_string()),
            });
        }
    };
    let additional_available = MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
        .saturating_sub(usage.thread_bytes)
        .min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL.saturating_sub(usage.global_bytes));
    if additional_available < metadata_budget {
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing_bytes,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes,
                &canonical.unavailable_ranges,
                existing_bytes,
            ),
            error: Some("artifact metadata does not fit the retained-family budget".into()),
        });
    }
    let retained_bytes = staged.prepared.retained_bytes
        .min(existing_bytes.saturating_add(additional_available.saturating_sub(metadata_budget)));
    if retained_bytes < staged.prepared.retained_bytes {
        // Exact prefix digest, line offsets and sidecar bytes depend on the
        // selected length. Rebuild them outside both retention locks, then
        // check capacity again before installing anything.
        drop(_retention_permit);
        return staged.prepare_smaller(retained_bytes, deadline);
    }
    #[cfg(windows)]
    let _cache_mutation = immutable_snapshot_cache::shared().mutating(&path);
    let retention_token = capture_retention_token(directory);
    let staged_segments = std::mem::take(&mut staged.segments);
    let PreparedCanonicalCommit {
        complete, unavailable_ranges, metadata_bytes, ..
    } = &mut staged.prepared;
    let complete = *complete;
    let unavailable_ranges = std::mem::take(unavailable_ranges);
    // Retention excludes GC during the nonblocking shared-to-exclusive handoff.
    // Readers own the base for the entire family, so attachment must defer while
    // any snapshot acquisition still needs the old segments or sidecar.
    drop(staged.base_lease.take());
    let family_lease = open_regular_artifact(&path).and_then(|(file, _)| {
        file.try_lock()
            .map_err(|_| ReadToolOutputError::StillWriting)?;
        Ok(file)
    });
    let _family_lease = match family_lease {
        Ok(file) => file,
        Err(error) => {
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: existing_bytes,
                complete: false,
                unavailable_ranges: normalized_unavailable_ranges(
                    canonical.exact_bytes,
                    &canonical.unavailable_ranges,
                    existing_bytes,
                ),
                error: Some(error.for_model()),
            });
        }
    };
    if let Err(err) = begin_logical_artifact_transaction(&path, true) {
        reject_stale_delta(&retention_token);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing_bytes,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes,
                &canonical.unavailable_ranges,
                existing_bytes,
            ),
            error: Some(format!("failed to begin artifact transaction: {err}")),
        });
    }
    match install_staged_logical_segments_blocking(&path, staged_segments, retained_bytes) {
        Ok(_) => {}
        Err((start, staged_path, err)) => {
            reject_stale_delta(&retention_token);
            let _ = reconcile_logical_artifact_transaction(&path);
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: start,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(start, canonical.exact_bytes)],
                error: Some(format!(
                    "failed to install staged artifact segment `{}`: {err}",
                    staged_path.display()
                )),
            });
        }
    }
    staged._stage_owner.pending_segments_installed = true;
    let sidecar = logical_metadata_path(&path);
    #[cfg(windows)]
    let _sidecar_cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(&sidecar);
    let write = write_bytes_atomically(&sidecar, metadata_bytes);
    if let Err(err) = write {
        let _ = reconcile_logical_artifact_transaction(&path);
        reject_stale_delta(&retention_token);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing_bytes,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes,
                &canonical.unavailable_ranges,
                existing_bytes,
            ),
            error: Some(format!("failed to write artifact metadata: {err}")),
        });
    }
    if let Err(err) = finish_logical_artifact_transaction(&path) {
        reject_stale_delta(&retention_token);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes,
            complete: false,
            unavailable_ranges,
            error: Some(format!("failed to commit artifact transaction: {err}")),
        });
    }
    let disk_bytes = retained_bytes.saturating_add(metadata_bytes.len() as u64);
    match artifact_retention_record_with_bytes_blocking(&path, disk_bytes) {
        Ok(Some(record)) => publish_known_record(
            &retention_token,
            record,
        ),
        Ok(None) => publish_known_remove(
            &retention_token,
            &path,
            false,
        ),
        Err(_) => reject_stale_delta(&retention_token),
    }
    Ok(CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes,
        complete,
        unavailable_ranges,
        error: None,
    })
}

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

fn rollback_logical_artifact_creation(token: &RetentionIndexToken, path: &Path) {
    match remove_logical_artifact_files(path) {
        Ok(()) => publish_known_remove(token, path, false),
        Err(_) => reject_stale_delta(token),
    }
}

type EvictionFamilyMembers = Vec<(PathBuf, bool)>;

/// Reuse one bounded listing within a hold of the cooperative retention lock.
/// A later pass creates a new inventory. Incomplete or oversized observations
/// fall back to the exact single-family scan, never to an empty family.
#[derive(Default)]
struct EvictionFamilyInventory {
    directories: BTreeMap<PathBuf, Option<BTreeMap<String, EvictionFamilyMembers>>>,
}

impl EvictionFamilyInventory {
    fn take(&mut self, path: &Path) -> std::io::Result<EvictionFamilyMembers> {
        let Some(directory) = path.parent() else { return logical_artifact_family_members(path); };
        let Some(stem) = path.file_stem().and_then(|part| part.to_str()) else {
            return logical_artifact_family_members(path);
        };
        if stem.parse::<ToolOutputArtifactId>().ok().is_none_or(|id| id.to_string() != stem)
            || !retention_shared_lock_held(&tool_output_root_for_directory(directory))
        {
            return logical_artifact_family_members(path);
        }
        if !self.directories.contains_key(directory) && self.directories.len() < 4 {
            self.directories.insert(directory.to_path_buf(), Self::scan(directory)?);
        }
        let Some(Some(families)) = self.directories.get_mut(directory) else {
            return logical_artifact_family_members(path);
        };
        let mut members = families.remove(stem).unwrap_or_default();
        // Ordinary files and fixed sidecars need no directory listing and are
        // observed immediately under the selected family's writer lock.
        for (member, remove) in [
            (path.to_path_buf(), true),
            (logical_metadata_path(path), true),
            (active_tool_history_protection_path(path), true),
            (path.with_extension(DURABLE_RECEIPT_PROTECTION_EXTENSION), true),
            (path.with_extension("status"), false),
        ] {
            match std::fs::symlink_metadata(&member) {
                Ok(_) => members.push((member, remove)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(members)
    }

    fn scan(directory: &Path) -> std::io::Result<Option<BTreeMap<String, EvictionFamilyMembers>>> {
        let mut families = BTreeMap::<String, EvictionFamilyMembers>::new();
        let mut charge = 0_usize;
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { return Ok(None); };
            // Only extra segments require discovery. A large directory full
            // of small protected receipts should not fill the inventory.
            if let Some((stem, _)) = name.split_once(".segment-") {
                let path = entry.path();
                charge = charge.saturating_add(256 + 2 * path.as_os_str().len() + stem.len());
                if charge > 1024 * 1024 {
                    return Ok(None);
                }
                families.entry(stem.to_owned()).or_default().push((path, true));
            }
        }
        Ok(Some(families))
    }
}

#[cfg(windows)]
fn visit_windows_artifact_family(
    directory: &Path,
    stem: &str,
    mut visit: impl FnMut(&std::ffi::OsStr, u64) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    use std::mem::MaybeUninit;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        WIN32_FIND_DATAW,
    };

    if !stem.parse::<ToolOutputArtifactId>().ok().is_some_and(|id| id.to_string() == stem) {
        // Keep the exact legacy observation for noncanonical names; never
        // reinterpret their literal filesystem characters as wildcards.
        return Ok(false);
    }
    let prefix = format!("{stem}.");
    let pattern = std::fs::canonicalize(directory)?.join(format!("{prefix}*"));
    let encoded: Vec<u16> = pattern.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    if encoded[..encoded.len() - 1].contains(&0) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"));
    }

    struct SearchHandle(HANDLE);
    impl Drop for SearchHandle {
        fn drop(&mut self) {
            // SAFETY: only the successfully opened enumeration is stored here.
            unsafe { FindClose(self.0) };
        }
    }
    let mut data = MaybeUninit::<WIN32_FIND_DATAW>::uninit();
    // SAFETY: the absolute search pattern is NUL terminated, the optional
    // search filter is unused, and the aligned output buffer is large enough.
    let handle = unsafe {
        FindFirstFileExW(encoded.as_ptr(), FindExInfoBasic, data.as_mut_ptr().cast(),
            FindExSearchNameMatch, std::ptr::null(), 0)
    };
    if handle == INVALID_HANDLE_VALUE {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            return Ok(true); // Existing directory, no files for that family.
        }
        if error.kind() == std::io::ErrorKind::Unsupported {
            return Ok(false);
        }
        return Err(error);
    }
    let handle = SearchHandle(handle);
    loop {
        // SAFETY: successful Find{First,Next}FileW initialized the record.
        let item = unsafe { data.assume_init_ref() };
        let name = &item.cFileName[..item.cFileName.iter().position(|c| *c == 0)
            .unwrap_or(item.cFileName.len())];
        let name = std::ffi::OsString::from_wide(name);
        // Windows patterns can match case-folded names or aliases. Keep the
        // original exact family-name rule before the caller sizes or removes.
        if name.to_string_lossy().starts_with(&prefix) {
            let bytes = (u64::from(item.nFileSizeHigh) << 32) | u64::from(item.nFileSizeLow);
            visit(&name, bytes)?;
        }
        // SAFETY: the search handle is owned and data is an aligned output buffer.
        if unsafe { FindNextFileW(handle.0, data.as_mut_ptr()) } == 0 {
            let error = std::io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(true)
            } else {
                Err(error)
            };
        }
    }
}

/// One observed family for eviction accounting and removal. The status file
/// is diagnostic-only; transaction markers are retired last.
fn logical_artifact_family_members(path: &Path) -> std::io::Result<Vec<(PathBuf, bool)>> {
    let Some(directory) = path.parent() else { return Ok(Vec::new()); };
    let stem = path.file_stem().and_then(|value| value.to_str()).unwrap_or_default();
    let base = format!("{stem}.log");
    let meta = format!("{stem}.meta.json");
    let segments = format!("{stem}.segment-");
    let history = format!("{stem}.{ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION}");
    let receipt = format!("{stem}.{DURABLE_RECEIPT_PROTECTION_EXTENSION}");
    let status = format!("{stem}.status");
    let mut members = Vec::new();
    let mut observe = |name: &std::ffi::OsStr| {
        let observed = name.to_string_lossy();
        if observed == status {
            members.push((directory.join(name), false));
        } else if observed == base || observed == meta || observed == history || observed == receipt
            || observed.starts_with(segments.as_str())
        {
            members.push((directory.join(name), true));
        }
    };
    #[cfg(windows)]
    if visit_windows_artifact_family(directory, stem, |name, _| { observe(name); Ok(()) })? {
        return Ok(members);
    }
    for entry in std::fs::read_dir(directory)? {
        observe(&entry?.file_name());
    }
    Ok(members)
}

fn remove_logical_artifact_files(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let _cache_mutation = immutable_snapshot_cache::shared().mutating(path);
    let members = logical_artifact_family_members(path)?;
    remove_listed_logical_artifact_files(path, &members)
}

fn remove_listed_logical_artifact_files(
    path: &Path,
    members: &[(PathBuf, bool)],
) -> std::io::Result<()> {
    for (member, should_remove) in members {
        if !*should_remove {
            continue;
        }
        #[cfg(windows)]
        let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(member);
        match std::fs::remove_file(member) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        retire_pending_artifact_sync(member);
    }
    match std::fs::remove_file(logical_transaction_path(path)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn create_new_protection_marker(marker: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(marker)?;
    if let Err(err) = file.write_all(contents).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(marker);
        return Err(err);
    }
    Ok(())
}


#[derive(Debug)]
enum ArtifactVerificationError {
    Invalid(String),
    Unavailable(String),
}

impl ArtifactVerificationError {
    fn message(self) -> String {
        match self {
            Self::Invalid(message) | Self::Unavailable(message) => message,
        }
    }

    fn read(error: ReadToolOutputError) -> Self {
        let message = format!("artifact is not retrievable: {}", error.for_model());
        if matches!(error, ReadToolOutputError::Expired | ReadToolOutputError::Corrupt(_)) {
            Self::Invalid(message)
        } else {
            Self::Unavailable(message)
        }
    }
}

fn verify_tool_history_artifact_blocking(
    path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    expected_metadata: Option<&LogicalArtifactMetadata>,
) -> Result<File, ArtifactVerificationError> {
    let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.parse::<ToolOutputArtifactId>().ok())
        .ok_or_else(|| {
            ArtifactVerificationError::Invalid("invalid tool-output artifact id".to_string())
        })?;
    let (mut metadata, snapshot, family_lease) =
        load_logical_metadata_with_snapshot(path, id).map_err(ArtifactVerificationError::read)?;
    if !metadata.capture_complete
        || !metadata.complete
        || metadata.canonical_bytes != expected_bytes
        || metadata.retained_bytes != expected_bytes
        || !metadata.unavailable_ranges.is_empty()
    {
        return Err(ArtifactVerificationError::Invalid(
            "artifact byte count does not match receipt metadata".to_string(),
        ));
    }
    if metadata.canonical_sha256 != expected_sha256
        || metadata
            .retained_sha256
            .as_deref()
            .is_some_and(|digest| digest != expected_sha256)
    {
        return Err(ArtifactVerificationError::Invalid(
            "artifact digest does not match receipt metadata".to_string(),
        ));
    }
    if let Some(expected_metadata) = expected_metadata {
        if let Some(bytes) = &snapshot {
            metadata.json_pointers = CanonicalJsonIndex::from_wire_map(
                raw_json_pointer_index(bytes).unwrap_or_default(),
            );
            if !metadata.json_pointers.is_empty() {
                metadata.canonical_kind = CanonicalToolResultKind::Json;
            }
        }
        if &metadata != expected_metadata {
            return Err(ArtifactVerificationError::Invalid(
                "target artifact collision has different metadata".to_string(),
            ));
        }
    }
    // Raw loading already authenticates the bytes; logical loading validates
    // every segment, its lock, digest and index exactly once.
    snapshot
        .map_or_else(|| load_validated_logical_snapshot(path, &metadata), Ok)
        .map_err(ArtifactVerificationError::read)?;
    // A verified inherited receipt is also a durability dependency after a
    // process restart. Keep enrollment in the existing verification pass.
    defer_artifact_sync(path);
    for segment in &metadata.segments {
        defer_artifact_sync(&logical_segment_path(path, segment.index));
    }
    defer_artifact_sync(&logical_metadata_path(path));
    Ok(family_lease)
}

/// The caller owns a complete receipt from this module's creation transaction.
/// Check only whether its marker survived session reconciliation during staging.
pub async fn created_source_snapshot_is_protected(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
) -> Result<bool, String> {
    let path = codex_home.join("tool-output").join(thread_id).join(format!("{artifact_id}.log"));
    run_blocking_artifact_io(move || artifact_is_protected_blocking(&path))
        .await
        .map_err(|error| format!("failed to inspect new source protection: {error}"))
}


/// Protects an artifact only after confinement, size, and digest checks succeed.
pub async fn protect_active_tool_history_artifact(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<(), String> {
    protect_active_tool_history_artifacts(
        codex_home,
        thread_id,
        BTreeMap::from([(
            artifact_id.to_string(),
            (expected_bytes, expected_sha256.to_string()),
        )]),
    )
    .await
}

/// Protect a checkpoint's references under one admission/retention lock. Validate
/// the complete set before publishing markers; interrupted publication is safe
/// to reconcile from the durable history using the existing pruning owner.
pub(crate) async fn protect_active_tool_history_artifacts(
    codex_home: &Path,
    thread_id: &str,
    references: BTreeMap<String, (u64, String)>,
) -> Result<(), String> {
    protect_tool_history_artifact_batch(codex_home, thread_id, references, false)
        .await
        .map(|_| ())
}

/// Lifecycle preparation must retain healthy siblings even when one receipt
/// is stale or corrupt. It shares the strict admission owner's worker and lock.
pub async fn protect_retrievable_tool_history_artifacts(
    codex_home: &Path,
    thread_id: &str,
    references: BTreeMap<String, (u64, String)>,
) -> Result<BTreeSet<String>, String> {
    protect_tool_history_artifact_batch(codex_home, thread_id, references, true).await
}

async fn protect_tool_history_artifact_batch(
    codex_home: &Path,
    thread_id: &str,
    references: BTreeMap<String, (u64, String)>,
    best_effort: bool,
) -> Result<BTreeSet<String>, String> {
    if references.is_empty() {
        return Ok(BTreeSet::new());
    }
    let home = codex_home.to_path_buf();
    let thread = thread_id.to_string();
    let directory = home.join("tool-output").join(&thread);
    let verification_directory = directory.clone();
    // Validate the entire strict set before publishing a marker. Shared family
    // leases travel with the verified paths so GC or attachment cannot change
    // them while this operation waits for retention admission.
    let (residency, verified) = tokio::task::spawn_blocking(move || {
        let residency = artifact_residency_file(&home, &thread, false)
            .map_err(|error| format!("failed to acquire artifact protection residency: {error}"))?;
        let mut verified = Vec::new();
        for (id, (bytes, sha256)) in &references {
            let result = id
                .parse::<ToolOutputArtifactId>()
                .ok()
                .filter(|parsed| parsed.to_string() == *id)
                .ok_or_else(|| {
                    ArtifactVerificationError::Invalid(
                        "invalid tool-output artifact id".to_string(),
                    )
                })
                .and_then(|_| {
                    verify_tool_history_artifact_blocking(
                        &verification_directory.join(format!("{id}.log")),
                        *bytes,
                        sha256,
                        None,
                    )
                });
            match result {
                Ok(lease) => verified.push((id.clone(), lease)),
                Err(ArtifactVerificationError::Invalid(_)) if best_effort => {}
                Err(error) => return Err(error.message()),
            }
        }
        Ok((residency, verified))
    })
    .await
    .map_err(|error| format!("artifact protection verification worker failed: {error}"))??;
    if verified.is_empty() {
        return Ok(BTreeSet::new());
    }
    let (root, semaphore) = retention_sweep_admission_for_directory(&directory)
        .await
        .map_err(|error| format!("artifact protection admission worker failed: {error}"))?;
    let process_permit = semaphore
        .acquire_owned()
        .await
        .map_err(|error| format!("failed to acquire artifact retention admission: {error}"))?;
    tokio::task::spawn_blocking(move || {
        let _residency = residency;
        let _permit = retention_sweep_permit_blocking(&root, process_permit).map_err(|error| {
            record_retention_sweep_permit_failure(&root, &error);
            format!("failed to acquire artifact retention lock: {error}")
        })?;
        let mut protected = BTreeSet::new();
        for (id, _lease) in verified {
            publish_tool_history_protection(&directory.join(format!("{id}.log")))?;
            protected.insert(id);
        }
        Ok(protected)
    })
    .await
    .map_err(|error| format!("artifact protection worker failed: {error}"))?
}

// The caller holds the verified artifact's family lease and root retention
// ownership. A verified protected family is absent from the evictable index.
fn publish_tool_history_protection(path: &Path) -> Result<(), String> {
    let directory = path.parent().ok_or_else(|| "artifact has no owning directory".to_string())?;
    let token = capture_retention_token(directory);
    let marker = active_tool_history_protection_path(path);
    let result = (|| {
        match std::fs::symlink_metadata(&marker) {
            Ok(_) => {
                let file = open_protection_marker(&marker)
                    .map_err(|error| format!("failed to open artifact protection: {error}"))?;
                if !protection_marker_matches(file, ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES)
                    .map_err(|error| format!("failed to inspect artifact protection: {error}"))?
                {
                    return Err("active tool-history protection marker is invalid".to_string());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_new_protection_marker(&marker, ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES)
                    .map_err(|error| format!("failed to protect artifact: {error}"))?;
            }
            Err(error) => return Err(format!("failed to inspect artifact protection: {error}")),
        }
        sync_parent_directory(&marker)
            .map_err(|error| format!("failed to sync active tool-history protection: {error}"))?;
        publish_known_remove(&token, path, false);
        Ok(())
    })();
    if result.is_err() {
        reject_stale_delta(&token);
    }
    result
}

/// Removes obsolete active-history markers after the replacement ledger snapshot
/// commits, retaining every referenced key without revalidating artifact bytes.
pub async fn prune_active_tool_history_artifact_protection(
    codex_home: &Path,
    thread_id: &str,
    referenced_artifacts: &BTreeMap<String, (u64, String)>,
) -> Result<(), String> {
    let directory = codex_home.join("tool-output").join(thread_id);
    let (root, semaphore) = retention_sweep_admission_for_directory(&directory)
        .await
        .map_err(|error| format!("artifact pruning admission worker failed: {error}"))?;
    let process_permit = semaphore
        .acquire_owned()
        .await
        .map_err(|error| format!("failed to acquire artifact pruning admission: {error}"))?;
    let referenced_artifacts = referenced_artifacts.clone();
    // Admission moves into the only filesystem worker before it can block on the
    // OS lock. Neither cancellation nor a one-thread pool can release ownership
    // early or strand nested filesystem work behind this worker.
    tokio::task::spawn_blocking(move || {
        let retention_token = capture_retention_token(&directory);
        let _permit = retention_sweep_permit_blocking(&root, process_permit).map_err(|error| {
            record_retention_sweep_permit_failure(&root, &error);
            reject_stale_delta(&retention_token);
            format!("failed to acquire artifact pruning retention lock: {error}")
        })?;
    let pruning: Result<Vec<PathBuf>, String> = (|| {
        let mut touched = Vec::new();
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&directory) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => { reject_stale_delta(&retention_token); return Ok(touched); },
                    Err(error) => {
                        return Err(format!(
                            "failed to inspect active tool-history protection directory: {error}"
                        ));
                    }
                    Ok(_) => {
                        return Err(format!(
                            "failed to read active tool-history protection directory: {error}"
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(format!(
                    "failed to read active tool-history protection directory: {error}"
                ));
            }
        };
        for entry in entries {
            let entry = entry.map_err(|error| format!("failed to read active tool-history protection entry: {error}"))?;
            let marker = entry.path();
            if marker.extension().and_then(|extension| extension.to_str())
                != Some(ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION)
            {
                continue;
            }
            if marker
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|artifact_id| referenced_artifacts.contains_key(artifact_id))
            {
                continue;
            }
            std::fs::remove_file(&marker).map_err(|error| {
                format!(
                    "failed to remove obsolete active tool-history protection `{}`: {error}",
                    marker.display()
                )
            })?;
            touched.push(marker.with_extension("log"));
        }
        sync_parent_directory(&directory.join("retention-sync")).map_err(|error| {
            format!("failed to sync pruned active tool-history protection: {error}")
        })?;
        Ok(touched)
    })();
        let result = (|| {
            // Publish only the artifacts whose protection changed. Referenced
            // markers and their bytes are never revalidated by pruning.
            let touched = pruning?;
            if touched.is_empty() {
                return Ok(());
            }
            let family_stem = |path: &Path| {
                path.file_stem().and_then(|stem| stem.to_str()).filter(|stem| {
                    stem.parse::<ToolOutputArtifactId>().is_ok()
                }).map(str::to_owned)
            };
            let mut sizes = touched.iter().filter_map(|path| family_stem(path))
                .map(|stem| (stem, 0_u64)).collect::<BTreeMap<_, _>>();
            if !sizes.is_empty() {
                for entry in std::fs::read_dir(&directory)
                    .map_err(|error| format!("failed to list pruned artifact families: {error}"))?
                {
                    let entry = entry.map_err(|error| format!("failed to list a pruned artifact family: {error}"))?;
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else { continue };
                    // Use the original family prefix, including stray segment suffixes.
                    let Some(stem) = name.split_once(".segment-").map(|(stem, _)| stem)
                        .or_else(|| name.strip_suffix(".log"))
                        .or_else(|| name.strip_suffix(".meta.json"))
                    else { continue };
                    let Some(bytes) = sizes.get_mut(stem) else { continue };
                    let len = entry.metadata()
                        .map_err(|error| format!("failed to size a pruned artifact family: {error}"))?
                        .len();
                    *bytes = bytes.checked_add(len).ok_or_else(|| "pruned artifact byte total overflowed".to_string())?;
                }
            }
            for path in touched {
                let bytes = path.file_stem().and_then(|stem| stem.to_str())
                    .and_then(|stem| sizes.get(stem)).copied();
                let record = match bytes {
                    Some(bytes) => artifact_retention_record_with_bytes_blocking(&path, bytes),
                    // Preserve the legacy observation for non-canonical names.
                    None => artifact_retention_record_blocking(&path),
                };
                match record {
                    Ok(Some(record)) => publish_known_record(
                        &retention_token, record,
                    ),
                    Ok(None) => publish_known_remove(
                        &retention_token, &path, false,
                    ),
                    Err(error) => return Err(format!("failed to index pruned artifact protection: {error}")),
                }
            }
            Ok(())
        })();
        if result.is_err() {
            reject_stale_delta(&retention_token);
        }
        result
    }).await.map_err(|error| format!("active tool-history protection pruning worker failed: {error}"))?
}

/// Reconciles the `active_tool_history` owner after resume, fork, compaction,
/// or history replacement.
pub async fn reconcile_active_tool_history_artifact_protection(
    codex_home: &Path,
    thread_id: &str,
    referenced_artifacts: &BTreeMap<String, (u64, String)>,
) -> Result<BTreeSet<String>, String> {
    let live = protect_retrievable_tool_history_artifacts(
        codex_home,
        thread_id,
        referenced_artifacts.clone(),
    )
    .await?;

    let directory = codex_home.join("tool-output").join(thread_id);
    let retention_token = match capture_retention_token_async(&directory).await {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact protection reconciliation preparation failed");
            return Ok(live);
        }
    };
    let Some(permit) = retention_sweep_permit_for_directory(&directory).await else {
        reject_stale_delta(&retention_token);
        return Ok(live);
    };
    let failure_token = retention_token.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => {
                reject_stale_delta(&retention_token);
                return live;
            }
        };
        loop {
            let entry = match entries.next().transpose() {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(_) => {
                    reject_stale_delta(&retention_token);
                    return live;
                }
            };
            let marker = entry.path();
            if marker.extension().and_then(|extension| extension.to_str())
                != Some(ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION)
            {
                continue;
            }
            let Some(artifact_id) = marker.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if live.contains(artifact_id) {
                continue;
            }
            match std::fs::remove_file(&marker) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => reject_stale_delta(&retention_token),
            }
        }
        if sync_parent_directory(&directory.join("retention-sync")).is_err() {
            reject_stale_delta(&retention_token);
            return live;
        }
        // Only this thread's markers changed, so its directory's listing
        // corrects the index. A full-root rebuild here held the shared lock.
        let installed_mode = refresh_retention_thread_directory_blocking(
            &retention_token.root,
            &normalized_retention_path(&directory),
        );
        note_completed_protection_reconciliation(&retention_token.root, installed_mode);
        live
    })
    .await
    {
        Ok(live) => Ok(live),
        Err(error) => {
            reject_stale_delta(&failure_token);
            tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact protection reconciliation worker failed");
            Err(format!(
                "artifact protection reconciliation worker failed: {error}"
            ))
        }
    }
}

pub async fn replace_raw_output_artifact(
    artifact: &RawOutputArtifact,
    output: &[u8],
) -> RawOutputArtifact {
    if let RawOutputArtifact::Pending {
        codex_home,
        thread_id,
    } = artifact
    {
        return if output.len() > LAZY_RAW_OUTPUT_ARTIFACT_THRESHOLD_BYTES {
            create_raw_output_artifact(codex_home, thread_id, output).await
        } else {
            artifact.clone()
        };
    }
    let RawOutputArtifact::Stored {
        id,
        path,
        bytes,
        handle,
        ..
    } = artifact
    else {
        return artifact.clone();
    };
    let retention_token = match capture_retention_token_async(
        path.parent().unwrap_or_else(|| Path::new(".")),
    )
    .await
    {
        Ok(token) => token,
        Err(error) => {
            return failed_with_owned_path(
                path.clone(),
                *bytes,
                format!(
                    "failed to prepare `{}` for replacement: {error}",
                    path.display()
                ),
                None,
            )
            .await;
        }
    };

    match lock_artifact_handle(handle, path).await {
        Ok(file) => {
            let retained = &output[..output.len().min(MAX_RAW_OUTPUT_ARTIFACT_BYTES)];
            let truncated = retained.len() != output.len();
            if let Err(error) = invalidate_raw_capture_metadata(path).await {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    *bytes,
                    format!("failed to invalidate raw capture status: {error}"),
                    Some(&retention_token),
                )
                .await;
            }
            // Replacement is a new data generation even after an earlier
            // successful barrier. Retain it before the first mutating await.
            defer_artifact_sync(path);
            if let Err(err) = file.set_len(0).await {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    *bytes,
                    format!(
                        "failed to truncate `{}` for replacement: {err}",
                        path.display()
                    ),
                    Some(&retention_token),
                )
                .await;
            }
            let (mut file, retained_sha256) =
                match write_raw_output_with_hash(file, retained, None).await {
                    Ok(written) => written,
                    Err(err) => {
                        return failed_with_owned_path(
                            path.clone(),
                            0,
                            format!("failed to replace `{}`: {err}", path.display()),
                            Some(&retention_token),
                        )
                        .await;
                    }
                };
            if let Err(err) = file.flush().await {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    format!("failed to flush `{}`: {err}", path.display()),
                    Some(&retention_token),
                )
                .await;
            }
            if let Err(error) = write_raw_capture_metadata(
                path,
                Some(*id),
                retained.len() as u64,
                !truncated,
                retained_sha256,
            )
            .await
            {
                let _ = unlock_output_file(file).await;
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    format!("failed to persist raw capture status: {error}"),
                    Some(&retention_token),
                )
                .await;
            }
            if let Err(err) = unlock_output_file(file).await {
                return failed_with_owned_path(
                    path.clone(),
                    retained.len() as u64,
                    format!(
                        "failed to unlock `{}` after replacement: {err}",
                        path.display()
                    ),
                    Some(&retention_token),
                )
                .await;
            }
            enforce_retention_after_upsert(
                path.parent().unwrap_or_else(|| Path::new(".")),
                path,
                &retention_token,
            )
            .await;
            RawOutputArtifact::Stored {
                id: *id,
                path: path.clone(),
                bytes: retained.len() as u64,
                truncated,
                handle: handle.clone(),
                finalized: true,
                ceiling_gap: None,
            }
        }
        Err(err) => {
            failed_with_owned_path(
                path.clone(),
                *bytes,
                format!("failed to open and lock `{}` for replacement: {err}", path.display()),
                Some(&retention_token),
            )
            .await
        }
    }
}

async fn failed_with_owned_path(
    path: PathBuf,
    fallback_bytes: u64,
    message: String,
    retention_token: Option<&RetentionIndexToken>,
) -> RawOutputArtifact {
    let bytes = tokio::fs::metadata(&path)
        .await
        .map_or(fallback_bytes, |metadata| metadata.len());
    if let Some(retention_token) = retention_token {
        reject_stale_delta(retention_token);
    }
    enforce_retention(path.parent().unwrap_or_else(|| Path::new(".")), &path).await;
    RawOutputArtifact::Failed {
        id: artifact_id_from_path(&path),
        message,
        owned_path: Some(path),
        bytes,
    }
}

fn artifact_id_from_path(path: &Path) -> Option<ToolOutputArtifactId> {
    path.file_stem()?.to_str()?.parse().ok()
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadToolOutputError {
    InvalidArtifactId,
    InvalidRange(String),
    Expired,
    StillWriting,
    Io(String),
    Corrupt(String),
    /// The handle is missing here but retained in another thread's namespace.
    /// Reading stays confined to the calling thread; this only names the owner.
    OwnedByOtherThread {
        owner_thread_id: String,
        /// True only when the owner is a known spawned descendant of the caller.
        /// Subtree membership cannot be certified complete, so false is unknown.
        known_descendant: bool,
    },
}

impl ReadToolOutputError {
    pub fn for_model(&self) -> String {
        match self {
            Self::InvalidArtifactId => "artifact_id must be a UUID".to_string(),
            Self::InvalidRange(message) | Self::Io(message) | Self::Corrupt(message) => message.clone(),
            Self::Expired => ARTIFACT_EXPIRED_MESSAGE.to_string(),
            Self::StillWriting => ARTIFACT_WRITING_MESSAGE.to_string(),
            // The descendant hint uses the same live-subtree relation that
            // admits `source_thread_id`; that call re-verifies it.
            Self::OwnedByOtherThread {
                owner_thread_id,
                known_descendant: true,
            } => format!(
                "artifact handle was found in another thread ({owner_thread_id}, a descendant agent of this thread), not this one; this ownership hint does not authenticate its bytes or retention. To recover it, call read_tool_output again with source_thread_id \"{owner_thread_id}\" and the same artifact_id and selectors; that call re-verifies the descendant lineage. Output already in context remains usable. Do not replay its producer."
            ),
            Self::OwnedByOtherThread {
                owner_thread_id,
                known_descendant: false,
            } => format!(
                "artifact handle was found in another thread ({owner_thread_id}), not this one; this ownership hint does not authenticate its bytes or retention. For a verified descendant, use read_tool_output with source_thread_id; otherwise ask the owner for the needed evidence; output already in context remains usable. Do not replay its producer."
            ),
        }
    }
}


/// Borrowed lexical JSON addresses, with duplicate decoded names kept explicit.
struct RawJsonPointerIndex {
    pointers: BTreeMap<String, CanonicalJsonPointer>,
    ambiguous: BTreeSet<String>,
}

impl RawJsonPointerIndex {
    fn ambiguous(&self, pointer: &str) -> bool {
        self.ambiguous.iter().any(|path| {
            path == pointer
                || path
                    .strip_prefix(pointer)
                    .is_some_and(|tail| tail.starts_with('/'))
                || pointer
                    .strip_prefix(path)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
    }
}

/// Index borrowed lexical values without collapsing duplicate decoded keys.
fn lexical_json_pointer_index(contents: &[u8]) -> Option<RawJsonPointerIndex> {
    struct Members<'a>(BTreeMap<String, Option<&'a serde_json::value::RawValue>>);
    impl<'de> Deserialize<'de> for Members<'de> {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Members<'de>;
                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("a JSON object with borrowed lexical values")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut members = BTreeMap::new();
                    while let Some((key, value)) =
                        map.next_entry::<String, &'de serde_json::value::RawValue>()?
                    {
                        members
                            .entry(key)
                            .and_modify(|entry| *entry = None)
                            .or_insert(Some(value));
                    }
                    Ok(Members(members))
                }
            }
            deserializer.deserialize_map(Visitor)
        }
    }
    fn visit(
        raw: &serde_json::value::RawValue,
        base: usize,
        pointer: String,
        depth: usize,
        index: &mut RawJsonPointerIndex,
    ) -> Option<()> {
        if depth > 128 {
            return None;
        }
        let text = raw.get();
        let start = text.as_ptr() as usize - base;
        let mut children = Vec::new();
        if text.starts_with('{') {
            let Members(values) = serde_json::from_str(text).ok()?;
            for (key, value) in values {
                let child = format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"));
                if let Some(value) = value {
                    visit(value, base, child.clone(), depth + 1, index)?;
                } else {
                    index.ambiguous.insert(child.clone());
                }
                children.push(child);
            }
        } else if text.starts_with('[') {
            let values: Vec<&serde_json::value::RawValue> = serde_json::from_str(text).ok()?;
            for (position, value) in values.into_iter().enumerate() {
                let child = format!("{pointer}/{position}");
                visit(value, base, child.clone(), depth + 1, index)?;
                children.push(child);
            }
        }
        index.pointers.insert(
            pointer,
            CanonicalJsonPointer {
                range: CanonicalByteRange::new(start as u64, (start + text.len()) as u64),
                exact_bytes: text.len() as u64,
                direct_children: children,
                recovery_chunk_bytes: None,
            },
        );
        Some(())
    }
    let raw: &serde_json::value::RawValue = serde_json::from_slice(contents).ok()?;
    let mut index = RawJsonPointerIndex {
        pointers: BTreeMap::new(),
        ambiguous: BTreeSet::new(),
    };
    visit(
        raw,
        contents.as_ptr() as usize,
        String::new(),
        0,
        &mut index,
    )?;
    Some(index)
}

/// Compatibility producer API. The selector owner independently validates all
/// semantic requests, including ambiguity, before presenting decoded values.
pub fn raw_json_pointer_index(
    contents: &[u8],
) -> Option<BTreeMap<String, CanonicalJsonPointer>> {
    // Producer cache only; large selections get request-targeted indexes.
    if contents.len() > 16 * 1024 { return None; }
    lexical_json_pointer_index(contents).map(|index| index.pointers)
}

#[path = "command_output_artifact_json.rs"]
mod selective_json;

struct ValidatedJsonPointers {
    metadata: LogicalArtifactMetadata,
    index: Option<RawJsonPointerIndex>,
    error: Option<String>,
    unavailable_targets: BTreeMap<String, String>,
}

impl ValidatedJsonPointers {
    fn new(metadata: &LogicalArtifactMetadata, bytes: &[u8]) -> Self {
        // Small complete indexes remain transaction-local and reusable. Large
        // documents use a bounded request-targeted index instead.
        let syntax = metadata.complete.then(|| selective_json::validate(bytes));
        let index = (matches!(syntax, Some(Ok(()))) && bytes.len() <= 16 * 1024)
            .then(|| lexical_json_pointer_index(bytes)).flatten();
        let failure = match syntax {
            Some(Err(error)) => Some(error.message()),
            Some(Ok(())) if index.is_none() => {
                selective_json::index(bytes, &[String::new()]).err().map(|error| error.message())
            }
            _ => None,
        };
        let mut validated = Self::with_index(metadata, bytes, index, None);
        if let Some(failure) = failure {
            validated.error = Some(failure);
        }
        validated
    }

    fn for_selectors(metadata: &LogicalArtifactMetadata, bytes: &[u8], selectors: &[ToolOutputSelector]) -> Self {
        Self::for_selectors_cancellable(metadata, bytes, selectors, None, None)
    }

    fn for_selectors_cancellable(
        metadata: &LogicalArtifactMetadata,
        bytes: &[u8],
        selectors: &[ToolOutputSelector],
        cancellation: Option<&CancellationToken>,
        syntax: Option<&selective_json::SnapshotJsonSyntax>,
    ) -> Self {
        let targets = selectors.iter().filter_map(|selector| match selector {
            ToolOutputSelector::JsonPointer { pointer } => Some(pointer.clone()),
            _ => None,
        }).collect::<Vec<_>>();
        if !metadata.complete {
            return Self::with_index(metadata, bytes, None, Some(&targets));
        }
        let cancelled = || cancellation.is_some_and(CancellationToken::is_cancelled);
        let cancelled = cancellation.map(|_| &cancelled as &dyn Fn() -> bool);
        match selective_json::index_with_cached_syntax(bytes, &targets, cancelled, syntax) {
            Ok((index, failed)) => {
                let mut validated = Self::with_index(metadata, bytes, Some(index), Some(&targets));
                validated.unavailable_targets = failed.into_iter()
                    .map(|(target, error)| (target, error.message())).collect();
                validated
            }
            Err(error) => {
                let mut validated = Self::with_index(metadata, bytes, None, Some(&targets));
                validated.error = Some(error.message());
                validated
            }
        }
    }

    fn with_index(
        metadata: &LogicalArtifactMetadata,
        bytes: &[u8],
        mut index: Option<RawJsonPointerIndex>,
        targets: Option<&[String]>,
    ) -> Self {
        let error = if !metadata.complete {
            Some(
                "Incomplete JSON cannot establish unique semantic addresses; recover retained bytes.",
            )
        } else if let Some(index) = &index {
            // Persisted pointers are only a cache. Hints may differ, but paths,
            // lexical extents and child relationships must describe these bytes.
            let matches = |key: &String, entry: &CanonicalJsonPointer| {
                index.ambiguous(key)
                    || index.pointers.get(key).is_some_and(|actual| {
                        entry.range == actual.range
                            && entry.exact_bytes == actual.exact_bytes
                            && match targets {
                                Some(targets) if !targets.contains(key) => true,
                                Some(_) => validated_snapshot_range(bytes, actual.range).is_ok_and(|value| {
                                    json_child_directory_matches(value, key, &entry.direct_children)
                                }),
                                None => {
                                    // Same children, not same order.
                                    let mut expected = entry.direct_children.iter().collect::<Vec<_>>();
                                    let mut found = actual.direct_children.iter().collect::<Vec<_>>();
                                    expected.sort_unstable();
                                    found.sort_unstable();
                                    expected == found
                                }
                            }
                    })
            };
            let mismatch = !metadata.json_pointers.is_empty()
                && if targets.is_some() {
                    // The selective index contains only examined addresses.
                    // Compare exactly those entries without expanding unrelated
                    // compact producer addresses or scanning a flat sidecar.
                    index.pointers.keys().any(|key| {
                        if index.ambiguous(key) {
                            return false;
                        }
                        if !targets.is_some_and(|targets| targets.contains(key)) {
                            let actual = &index.pointers[key];
                            return metadata.json_pointers.extent(key)
                                != Some((actual.range, actual.exact_bytes));
                        }
                        !metadata.json_pointers.address(key)
                            .is_some_and(|entry| matches(key, &entry))
                    })
                } else if let Some(entries) = metadata.json_pointers.wire_entries() {
                    entries.iter().any(|(key, entry)| !matches(key, entry))
                        || index.pointers.keys().any(|key| {
                            !index.ambiguous(key) && !entries.contains_key(key)
                        })
                } else {
                    metadata.json_pointers.entry_count() != index.pointers.len()
                        || index.pointers.keys().any(|key| {
                            !metadata.json_pointers.address(key)
                                .is_some_and(|entry| matches(key, &entry))
                        })
                };
            mismatch.then_some("Persisted JSON pointer index does not match the retained bytes; recover bytes instead.")
        } else {
            Some(
                "JSON semantic-address index is unavailable; recover bytes or select a narrower pointer.",
            )
        };
        let mut verified = metadata.clone();
        verified.json_pointers = CanonicalJsonIndex::from_wire_map(index
            .as_mut()
            .map(|index| std::mem::take(&mut index.pointers))
            .unwrap_or_default());
        Self {
            metadata: verified,
            index,
            error: error.map(str::to_owned),
            unavailable_targets: BTreeMap::new(),
        }
    }

    fn error(&self, selector: &ToolOutputSelector) -> Option<&str> {
        let ToolOutputSelector::JsonPointer { pointer } = selector else {
            return None;
        };
        if let Some(error) = self.unavailable_targets.get(pointer) {
            return Some(error);
        }
        self.error.as_deref().or_else(|| self.index.as_ref().filter(|index| index.ambiguous(pointer))
            .map(|_| "JSON pointer is ambiguous because a decoded object member name is duplicated; recover bytes instead."))
    }
}

/// Compare a persisted cache to the retained bytes without building a second
/// child directory in the selective index.
fn json_child_directory_matches(bytes: &[u8], pointer: &str, children: &[String]) -> bool {
    let mut expected = children.iter().map(String::as_str).collect::<BTreeSet<_>>();
    if expected.len() != children.len() {
        return false;
    }
    let max_name_bytes = children.iter().map(String::len).max().unwrap_or_default()
        .saturating_sub(pointer.len().saturating_add(1));
    selective_json::for_each_child(bytes, max_name_bytes, None, |key| {
        expected.remove(selective_json::child_pointer(pointer, key).as_str())
    }).is_ok_and(|complete| complete && expected.is_empty())
}

fn read_artifact_metadata_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > MAX_CANONICAL_METADATA_BYTES {
        return Err(std::io::Error::other(
            "artifact metadata exceeds its bounded representation",
        ));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(MAX_CANONICAL_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CANONICAL_METADATA_BYTES {
        return Err(std::io::Error::other(
            "artifact metadata grew beyond its bounded representation",
        ));
    }
    Ok(bytes)
}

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
struct SnapshotReadLimit {
    max_bytes: usize,
    cancellation: CancellationToken,
    cancelled_message: &'static str,
    oversized_message: &'static str,
}

impl SnapshotReadLimit {
    fn check_cancelled(&self) -> Result<(), ReadToolOutputError> {
        if self.cancellation.is_cancelled() {
            return Err(ReadToolOutputError::Io(self.cancelled_message.into()));
        }
        Ok(())
    }

    fn check_size(&self, bytes: u64) -> Result<(), ReadToolOutputError> {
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

fn read_snapshot_payload<T>(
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

fn load_logical_metadata_with_snapshot(
    path: &Path,
    id: ToolOutputArtifactId,
) -> Result<(LogicalArtifactMetadata, Option<Vec<u8>>, File), ReadToolOutputError> {
    load_logical_metadata_with_observation(path, id, None, None)
}

fn load_logical_metadata_with_observation(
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


fn visit_logical_range(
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

fn load_validated_logical_snapshot(
    path: &Path,
    metadata: &LogicalArtifactMetadata,
) -> Result<Vec<u8>, ReadToolOutputError> {
    load_validated_logical_snapshot_with_limit(path, metadata, None)
}

fn verify_logical_payload_digest(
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

fn validate_logical_snapshot_metadata(metadata: &LogicalArtifactMetadata) -> Result<(), ReadToolOutputError> {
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

fn load_validated_logical_snapshot_with_limit(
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

// A small comparison still authenticates the entire committed family before
// yielding any verdict. On a cold logical read, stream that authentication
// and retain only the requested prefix; do not fill the full snapshot cache.
async fn load_authenticated_comparison_prefix(
    home: &Path,
    thread_id: &str,
    artifact_id: &str,
    prefix_bytes: usize,
    limit: SnapshotReadLimit,
) -> Result<comparison::Input, ReadToolOutputError> {
    limit.check_cancelled()?;
    let id = artifact_id.parse::<ToolOutputArtifactId>()
        .map_err(|_| ReadToolOutputError::InvalidArtifactId)?;
    if id.to_string() != artifact_id {
        return Err(ReadToolOutputError::InvalidArtifactId);
    }
    let path = home.join("tool-output").join(thread_id).join(format!("{id}.log"));
    tokio::task::spawn_blocking(move || {
        let failure = observe_canonical_retention(&path)?;
        #[cfg(windows)]
        if let Some(snapshot) = immutable_snapshot_cache::shared().read_cached(&path, id) {
            limit.check_cancelled()?;
            return Ok(comparison::Input::from_logical(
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
            return Ok(comparison::Input::from_logical(&metadata, raw));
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
            return Err(ReadToolOutputError::Corrupt(
                "artifact line index does not match its validated snapshot".into(),
            ));
        }
        Ok(comparison::Input::from_logical(&metadata, prefix))
    }).await.map_err(|err| ReadToolOutputError::Io(format!("failed to read artifact: {err}")))?
}

fn validated_snapshot_range(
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

type SelectorRangeAndChildren = (
    Option<CanonicalByteRange>,
    Vec<ToolOutputSelector>,
    Option<Value>,
);

fn selector_range(
    selector: &ToolOutputSelector,
    metadata: &LogicalArtifactMetadata,
) -> Result<Option<CanonicalByteRange>, ToolOutputSelectorStatus> {
    match selector {
        ToolOutputSelector::Bytes { start, end } => {
            // Like a lines end past EOF, a bytes end past the retained output clamps.
            if start > end || *start > metadata.retained_bytes {
                Err(ToolOutputSelectorStatus::Invalid)
            } else {
                Ok(Some(CanonicalByteRange::new(*start, (*end).min(metadata.retained_bytes))))
            }
        }
        ToolOutputSelector::Lines { start, end } => {
            if *start == 0 || end < start || *start > metadata.line_starts.len() {
                return Err(ToolOutputSelectorStatus::Invalid);
            }
            Ok(Some(CanonicalByteRange::new(
                metadata.line_starts[*start - 1],
                metadata.line_starts.get(*end).copied().unwrap_or(metadata.retained_bytes),
            )))
        }
        ToolOutputSelector::JsonPointer { pointer } => {
            if (!pointer.is_empty() && !pointer.starts_with('/'))
                || pointer.split('~').skip(1).any(|escape| !escape.starts_with(['0', '1']))
            {
                return Err(ToolOutputSelectorStatus::Invalid);
            }
            metadata.json_pointers.range(pointer).map(Some)
                .ok_or(ToolOutputSelectorStatus::NotFound)
        }
        ToolOutputSelector::Section { id } => metadata.sections.iter()
            .find(|section| section.id == *id && section.id != "_code_index"
                && section.id != source::structure::DEFERRED_STRUCTURE)
            .map(|section| section.canonical_range)
            .ok_or(ToolOutputSelectorStatus::NotFound),
        ToolOutputSelector::Tail { .. } | ToolOutputSelector::Search { .. } | ToolOutputSelector::Structured { .. } => Err(ToolOutputSelectorStatus::Invalid),
    }
}

fn selector_range_and_children(
    selector: &ToolOutputSelector,
    metadata: &LogicalArtifactMetadata,
) -> Result<SelectorRangeAndChildren, ToolOutputSelectorStatus> {
    let range = selector_range(selector, metadata)?;
    let (children, value) = match selector {
        // Complete JSON values already contain their children. Overflow can
        // enumerate a bounded optional directory lazily.
        ToolOutputSelector::Section { id } => {
            let section = metadata.sections.iter().find(|section| section.id == *id)
                .ok_or(ToolOutputSelectorStatus::NotFound)?;
            let children = section.children.iter().map(|id|
                ToolOutputSelector::Section { id: id.clone() }).collect::<Vec<_>>();
            let value = if range.is_none() {
                let mut value = serde_json::json!({
                    "section_id": section.id, "kind": "directory", "children": children,
                });
                if let Some(details) = &section.value { value["details"] = details.clone(); }
                Some(value)
            } else {
                section.value.as_ref()
                    .filter(|value| value.get("_code_identity").is_none())
                    .cloned()
            };
            (children, value)
        }
        _ => (Vec::new(), None),
    };
    Ok((range, children, value))
}

fn normalized_selector_order_key(
    selector: &ToolOutputSelector,
    metadata: &LogicalArtifactMetadata,
) -> (u64, u64, u8, String) {
    let serialized = serde_json::to_string(selector).unwrap_or_default();
    if let ToolOutputSelector::Search { start_byte, .. } = selector {
        return (*start_byte, *start_byte, 4, serialized);
    }
    match selector_range(selector, metadata) {
        Ok(Some(range)) => {
            let kind = match selector {
                ToolOutputSelector::Bytes { .. } => 0,
                ToolOutputSelector::Lines { .. } => 1,
                ToolOutputSelector::Section { .. } => 2,
                ToolOutputSelector::JsonPointer { .. } => 3,
                ToolOutputSelector::Tail { .. } | ToolOutputSelector::Search { .. } | ToolOutputSelector::Structured { .. } => unreachable!(),
            };
            (range.start, range.end, kind, serialized)
        }
        Ok(None) => (u64::MAX - 1, u64::MAX - 1, 2, serialized),
        Err(_) => (u64::MAX, u64::MAX, u8::MAX, serialized),
    }
}

/// Whether one selector would still come back complete.
///
/// A merged range is acceptable when it fits the fragment ceiling outright, or
/// when the auto-drain path can still return it whole in this same call. What
/// normalization must never produce is a range that can only come back as
/// `selector_too_large`, because the caller's own fragments would each have
/// succeeded.
///
/// This runs the same selection the read itself performs, on the real bytes, so
/// normalization and selection cannot disagree about what fits.
fn merged_selector_still_completes(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: &ToolOutputSelector,
    fragment_token_ceiling: usize,
    final_token_ceiling: usize,
) -> bool {
    let selected = select_logical_artifact(
        metadata,
        snapshot,
        selector.clone(),
        fragment_token_ceiling,
        final_token_ceiling,
        &[],
        None,
        usize::MAX,
        None,
        None,
    );
    match selected.status {
        ToolOutputSelectorStatus::Ok => true,
        ToolOutputSelectorStatus::SelectorTooLarge => {
            // Draining only counts when the read would actually accept the
            // drained result, which is the same ceiling the read applies.
            let Some(completed) =
                internally_drain_exact_subdivisions(
                    metadata,
                    snapshot,
                    &selected,
                    final_token_ceiling.saturating_add(RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN),
                )
            else {
                return false;
            };
            let individual = ReadToolOutputResult {
                artifact_id: metadata.artifact_id.clone(),
                canonical_sha256: metadata.canonical_sha256.clone(),
                canonical_bytes: metadata.canonical_bytes,
                retained_bytes: metadata.retained_bytes,
                capture_complete: metadata.capture_complete,
                complete: true,
                unavailable_ranges: Vec::new(),
                results: vec![completed],
            };
            response_fits_recovery_retry_avoidance_ceiling(&individual, final_token_ceiling)
        }
        _ => false,
    }
}

fn normalize_tool_output_selectors(
    selectors: Vec<ToolOutputSelector>,
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    fragment_token_ceiling: usize,
    final_token_ceiling: usize,
) -> Vec<ToolOutputSelector> {
    normalize_tool_output_selectors_with_fit(selectors, metadata, |selector| {
        merged_selector_still_completes(
            metadata,
            snapshot,
            selector,
            fragment_token_ceiling,
            final_token_ceiling,
        )
    })
}

fn normalize_tool_output_selectors_with_fit(
    selectors: Vec<ToolOutputSelector>,
    metadata: &LogicalArtifactMetadata,
    fits: impl Fn(&ToolOutputSelector) -> bool,
) -> Vec<ToolOutputSelector> {
    let mut byte_ranges = Vec::<(u64, u64)>::new();
    let mut line_ranges = Vec::<(usize, usize)>::new();
    let mut others = Vec::<ToolOutputSelector>::new();
    for selector in selectors {
        match selector {
            ToolOutputSelector::Bytes { start, end }
                if start <= end && end <= metadata.retained_bytes =>
            {
                byte_ranges.push((start, end));
            }
            ToolOutputSelector::Lines { start, end }
                if selector_range_and_children(
                    &ToolOutputSelector::Lines { start, end },
                    metadata,
                )
                .is_ok() =>
            {
                line_ranges.push((start, end));
            }
            selector if !others.contains(&selector) => others.push(selector),
            _ => {}
        }
    }

    // Normalization exists to remove duplicate and adjacent work, not to build
    // a range the caller never asked for and that cannot be returned. A merge
    // that would no longer fit the fragment ceiling is skipped, so selectors
    // that each fit keep working instead of collapsing into one that fails.
    let merged_bytes = normalize_byte_ranges_with_fit(byte_ranges, |start, end| {
        fits(&ToolOutputSelector::Bytes { start, end })
    });
    let merged_lines = normalize_line_ranges_within_ceiling(line_ranges, |start, end| {
        fits(&ToolOutputSelector::Lines { start, end })
    });

    let mut normalized = merged_bytes
        .into_iter()
        .map(|(start, end)| ToolOutputSelector::Bytes { start, end })
        .chain(
            merged_lines
                .into_iter()
                .map(|(start, end)| ToolOutputSelector::Lines { start, end }),
        )
        .chain(others)
        .collect::<Vec<_>>();
    normalized.sort_by_cached_key(|selector| normalized_selector_order_key(selector, metadata));
    normalized
}

/// Half-open byte unions; callers retain selector bindings and apply encoding
/// only after slicing the acquired bytes at each original selector boundary.
pub fn normalize_byte_ranges_with_fit(
    mut byte_ranges: Vec<(u64, u64)>,
    fits: impl Fn(u64, u64) -> bool,
) -> Vec<(u64, u64)> {
    byte_ranges.sort_unstable();
    let mut merged_bytes = Vec::<(u64, u64)>::new();
    for (start, end) in byte_ranges {
        match merged_bytes.last_mut() {
            Some((previous_start, previous_end)) if end <= *previous_end => {
                // A rejected parent must not erase a usable independent child.
                if (start, end) != (*previous_start, *previous_end)
                    && !fits(*previous_start, *previous_end)
                {
                    merged_bytes.push((start, end));
                }
            }
            Some((previous_start, previous_end)) if start <= *previous_end => {
                if fits(*previous_start, end) {
                    *previous_end = end;
                } else {
                    merged_bytes.push((start, end));
                }
            }
            _ => merged_bytes.push((start, end)),
        }
    }
    merged_bytes
}

pub fn normalize_line_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut normalized: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match normalized.last_mut() {
            Some((_, previous_end)) if start <= previous_end.saturating_add(1) => {
                *previous_end = (*previous_end).max(end);
            }
            _ => normalized.push((start, end)),
        }
    }
    normalized
}

/// Normalizes line ranges, declining any merge whose result would no longer
/// fit. Ranges the caller supplied individually stay individually readable.
fn normalize_line_ranges_within_ceiling(
    mut ranges: Vec<(usize, usize)>,
    fits: impl Fn(usize, usize) -> bool,
) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut normalized: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match normalized.last_mut() {
            Some((previous_start, previous_end)) if end <= *previous_end => {
                if (start, end) != (*previous_start, *previous_end)
                    && !fits(*previous_start, *previous_end)
                {
                    normalized.push((start, end));
                }
            }
            Some((previous_start, previous_end)) if start <= previous_end.saturating_add(1) => {
                if fits(*previous_start, end) {
                    *previous_end = end;
                } else {
                    normalized.push((start, end));
                }
            }
            _ => normalized.push((start, end)),
        }
    }
    normalized
}

fn invalid_selector_result(
    selector: ToolOutputSelector,
    message: impl Into<String>,
) -> ToolOutputSelectorResult {
    let mut result = ToolOutputSelectorResult::state(selector, ToolOutputSelectorStatus::Invalid);
    result.message = Some(message.into());
    result
}

/// A priced hydration fragment. Keep its envelope separate from the body so
/// rejected pages never allocate or serialize the underlying source.
struct SearchHydration {
    envelope: Value,
    range: CanonicalByteRange,
    body: Option<(bool, usize)>, // (UTF-8, JSON-encoded content bytes)
    serialized_bytes: usize,
}

impl SearchHydration {
    fn new(
        selector: &ToolOutputSelector,
        range: CanonicalByteRange,
        shared: bool,
        snapshot: &[u8],
        ceiling: usize,
        body_costs: &mut BTreeMap<(u64, u64), (bool, usize)>,
    ) -> Option<Self> {
        if !shared && range.len() > ceiling as u64 {
            return None;
        }
        let mut envelope = serde_json::json!({
            "selector": selector, "canonical_range": range, "exact_bytes": range.len(),
        });
        let body = if shared {
            envelope["shared"] = Value::Bool(true);
            None
        } else {
            let cost = *body_costs.entry((range.start, range.end)).or_insert_with(|| {
                let exact = &snapshot[range.start as usize..range.end as usize];
                if std::str::from_utf8(exact).is_ok() {
                    let escaped = exact.iter().map(|byte| match byte {
                        b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
                        0..=31 => 6,
                        _ => 1,
                    }).sum::<usize>();
                    (true, escaped)
                } else {
                    (false, exact.len().div_ceil(3).saturating_mul(4))
                }
            });
            envelope[if cost.0 { "text" } else { "data_base64" }] = Value::String(String::new());
            Some(cost)
        };
        let serialized_bytes = envelope.to_string().len().saturating_add(body.map_or(0, |(_, len)| len));
        Some(Self { envelope, range, body, serialized_bytes })
    }

    fn source_bytes(&self) -> u64 {
        self.body.map_or(0, |_| self.range.len())
    }

    fn materialize(mut self, snapshot: &[u8]) -> Value {
        if let Some((text, _)) = self.body {
            let bytes = &snapshot[self.range.start as usize..self.range.end as usize];
            if text {
                self.envelope["text"] = Value::String(String::from_utf8_lossy(bytes).into_owned());
            } else {
                self.envelope["data_base64"] = Value::String(BASE64_STANDARD.encode(bytes));
            }
        }
        self.envelope
    }
}

/// Each overlap part refers to one earlier UTF-8 body in this response.
/// Compare the whole and split forms by wire size so a reference does not
/// waste budget, but permit even a small reference when source bytes run out.
fn price_search_hydration(
    child: &ToolOutputSelector,
    range: CanonicalByteRange,
    delivered: &[(u64, u64)],
    snapshot: &[u8],
    wire_ceiling: usize,
    source_ceiling: u64,
    body_costs: &mut BTreeMap<(u64, u64), (bool, usize)>,
) -> Option<Vec<SearchHydration>> {
    let whole = (range.len() <= source_ceiling)
        .then(|| SearchHydration::new(child, range, false, snapshot, wire_ceiling, body_costs))
        .flatten()
        .filter(|part| part.serialized_bytes <= wire_ceiling);
    let mut split = Vec::new();
    let mut cursor = range.start;
    let mut remaining = source_ceiling;
    let mut found_shared = false;
    for &(body_start, body_end) in delivered {
        let left = body_start.max(cursor);
        let right = body_end.min(range.end);
        let boundary = |offset| {
            offset == body_start || offset == body_end
                || snapshot.get(offset as usize).is_some_and(|byte| byte & 0xc0 != 0x80)
        };
        if left >= right
            || (whole.is_some() && right - left < 256)
            || !boundary(left)
            || !boundary(right)
        {
            continue;
        }
        if cursor < left {
            let uncovered = CanonicalByteRange::new(cursor, left);
            if uncovered.len() > remaining { return whole.map(|whole| vec![whole]); }
            let Some(part) = SearchHydration::new(
                &ToolOutputSelector::Bytes { start: cursor, end: left }, uncovered, false,
                snapshot, wire_ceiling, body_costs,
            ) else { return whole.map(|whole| vec![whole]); };
            split.push(part);
            remaining -= uncovered.len();
        }
        let start = left.max(cursor);
        let selector = ToolOutputSelector::Bytes { start, end: right };
        // An exact shared range keeps its original line selector identity.
        split.push(SearchHydration::new(
            if start == range.start && right == range.end { child } else { &selector },
            CanonicalByteRange::new(start, right), true, snapshot, wire_ceiling, body_costs,
        )?);
        found_shared = true;
        cursor = right;
    }
    if !found_shared {
        return whole.map(|whole| vec![whole]);
    }
    if cursor < range.end {
        let tail = CanonicalByteRange::new(cursor, range.end);
        if tail.len() > remaining { return whole.map(|whole| vec![whole]); }
        let Some(part) = SearchHydration::new(
            &ToolOutputSelector::Bytes { start: tail.start, end: tail.end }, tail, false,
            snapshot, wire_ceiling, body_costs,
        ) else { return whole.map(|whole| vec![whole]); };
        split.push(part);
    }
    let split_bytes = split.iter().map(|part| part.serialized_bytes).sum::<usize>()
        .saturating_add(split.len().saturating_sub(1));
    if let Some(whole) = whole && (whole.serialized_bytes <= split_bytes || split_bytes > wire_ceiling) {
        return Some(vec![whole]);
    }
    (split_bytes <= wire_ceiling).then_some(split)
}

#[derive(Clone, Copy)]
enum SearchBudget {
    ResponseTokens(usize),
    SelectorBytes(usize),
}

type AuthenticatedSearchCountKey = ExactReuseKey<(String, u64), (String, String, u64), &'static str, bool>;

fn search_count_cache() -> &'static ExactResultCache<AuthenticatedSearchCountKey, usize> {
    static CACHE: OnceLock<ExactResultCache<AuthenticatedSearchCountKey, usize>> = OnceLock::new();
    CACHE.get_or_init(|| ExactResultCache::new(128, 256 * 1024))
}

fn remember_search_count(key: AuthenticatedSearchCountKey, count: usize) {
    let charge = key.inputs.0.len() + key.source_revision.0.len() + key.source_revision.1.len() + 128;
    search_count_cache().insert(key, Arc::new(count), charge);
}

// Reuse the exact matcher, coordinates, hydration and pagination for plain logs.
// The caller bounds and pins this one observation; its legacy status is not an
// authenticated producer receipt, so it must not enter the count cache.
fn search_argument_error(selector: &ToolOutputSelector, retained_bytes: u64) -> Option<String> {
    let ToolOutputSelector::Search { query, max_results, start_byte, .. } = selector else {
        unreachable!("search helper requires a search selector");
    };
    if query.is_empty() || query.len() > ARTIFACT_SEARCH_MAX_QUERY_BYTES {
        Some(format!("search query must contain 1..={ARTIFACT_SEARCH_MAX_QUERY_BYTES} UTF-8 bytes"))
    } else if *max_results == 0 {
        Some(format!("max_results must be between 1 and {ARTIFACT_SEARCH_MAX_RESULTS}"))
    } else if *start_byte > retained_bytes {
        Some(format!("start_byte must be within retained bytes 0..{retained_bytes}"))
    } else {
        None
    }
}

struct CommandSearchSnapshot {
    bytes: Vec<u8>,
    metadata: LogicalArtifactMetadata,
}

impl CommandSearchSnapshot {
    fn new(bytes: Vec<u8>, capture_complete: bool) -> Self {
        let metadata = LogicalArtifactMetadata {
            version: 0, artifact_id: String::new(),
            canonical_kind: CanonicalToolResultKind::Bytes,
            canonical_sha256: String::new(), retained_sha256: None,
            canonical_bytes: bytes.len() as u64, retained_bytes: bytes.len() as u64,
            capture_complete, complete: true, unavailable_ranges: Vec::new(),
            json_pointers: CanonicalJsonIndex::default(), sections: Vec::new(),
            line_starts: canonical_line_starts(&bytes).unwrap_or_default(), segments: Vec::new(),
        };
        Self { bytes, metadata }
    }

    fn select(&self, selector: ToolOutputSelector, max_bytes: usize) -> ToolOutputSelectorResult {
        self.select_cancellable(selector, max_bytes, None)
    }

    fn select_cancellable(
        &self,
        selector: ToolOutputSelector,
        max_bytes: usize,
        cancellation: Option<&CancellationToken>,
    ) -> ToolOutputSelectorResult {
        search_logical_artifact((&self.metadata, &self.bytes), selector, SearchBudget::SelectorBytes(max_bytes), usize::MAX, &[], None, cancellation)
    }
}

const RECOVERY_SELECTION_CANCELLED: &str = "artifact recovery cancelled before selection completed";

fn selection_cancelled(cancellation: Option<&CancellationToken>) -> bool {
    cancellation.is_some_and(CancellationToken::is_cancelled)
}

fn check_selection_cancelled(cancellation: Option<&CancellationToken>) -> Result<(), ReadToolOutputError> {
    if selection_cancelled(cancellation) {
        return Err(ReadToolOutputError::Io(RECOVERY_SELECTION_CANCELLED.into()));
    }
    Ok(())
}

/// Split candidate start positions, not the needle. A match which crosses a
/// boundary belongs to the left window and must keep its exact global offset.
fn find_literal_search_match(
    input: &[u8],
    query: &[u8],
    case_insensitive: bool,
    cancellation: Option<&CancellationToken>,
) -> Option<usize> {
    let find = |window: &[u8]| {
        if case_insensitive {
            codex_command_analysis::shell_output_summary::find_ascii_case_bytes(window, query)
        } else {
            memchr::memmem::find(window, query)
        }
    };
    if cancellation.is_none() {
        return find(input);
    }
    let overlap = query.len().saturating_sub(1);
    for start in (0..input.len().saturating_sub(overlap)).step_by(64 * 1024) {
        if selection_cancelled(cancellation) {
            return None;
        }
        let end = start.saturating_add(64 * 1024).saturating_add(overlap).min(input.len());
        if let Some(offset) = find(&input[start..end]) {
            return Some(start + offset);
        }
    }
    None
}

fn search_logical_artifact(
    (metadata, snapshot): (&LogicalArtifactMetadata, &[u8]),
    selector: ToolOutputSelector,
    budget: SearchBudget,
    source_bytes: usize,
    previous_results: &[ToolOutputSelectorResult],
    previous_cost: Option<&SelectorResponseCost>,
    cancellation: Option<&CancellationToken>,
) -> ToolOutputSelectorResult {
    if selection_cancelled(cancellation) {
        return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
    }
    if metadata.line_starts.is_empty() {
        return invalid_selector_result(selector,
            "line/search indexing exceeds its bounded representation; exact byte selectors remain available");
    }
    let (query, regex, start_byte, max_results, context_lines, case_insensitive, enclosing, exact_match_count) =
        match &selector {
            ToolOutputSelector::Search {
                query,
                regex,
                start_byte,
                max_results,
                context_lines,
                case_insensitive,
                enclosing,
                exact_match_count,
            } => (
                query.clone(),
                *regex,
                *start_byte,
                *max_results,
                *context_lines,
                *case_insensitive,
                *enclosing,
                *exact_match_count,
            ),
            _ => unreachable!("search helper requires a search selector"),
        };
    if let Some(message) = search_argument_error(&selector, metadata.retained_bytes) {
        return invalid_selector_result(selector, message);
    }
    let max_results = max_results.min(ARTIFACT_SEARCH_MAX_RESULTS);
    let context_lines = context_lines.min(ARTIFACT_SEARCH_MAX_CONTEXT_LINES);
    let query_bytes = query.as_bytes();
    let search_offset = usize::try_from(start_byte).unwrap_or(usize::MAX);
    let search_bytes = snapshot.get(search_offset..).unwrap_or_default();
    // Bound both compilation and repeated leftmost searches. Stop after one
    // lookahead match rather than counting an arbitrarily dense regex subject.
    // find_at uses the original bytes so anchors and boundaries survive paging.
    let mut candidates = None;
    let compiled = if regex {
        if snapshot.len() > ARTIFACT_REGEX_MAX_SEARCH_BYTES {
            if snapshot.len() <= MAX_RAW_OUTPUT_ARTIFACT_BYTES {
                candidates = regex_candidates::Candidates::new(&query, case_insensitive);
            }
            if candidates.is_none() {
                return invalid_selector_result(selector, format!(
                    "regex search above {ARTIFACT_REGEX_MAX_SEARCH_BYTES} retained bytes requires a bounded literal prefilter on at most {MAX_RAW_OUTPUT_ARTIFACT_BYTES} bytes; use literal search or exact byte/line selections of this artifact, never rerun its producer"
                ));
            }
        }
        match regex::bytes::RegexBuilder::new(&query)
            .unicode(false)
            .case_insensitive(case_insensitive)
            .size_limit(ARTIFACT_REGEX_SIZE_LIMIT)
            .dfa_size_limit(ARTIFACT_REGEX_SIZE_LIMIT)
            .nest_limit(64)
            .build()
        {
            Ok(compiled) => Some(compiled),
            Err(error) => return invalid_selector_result(selector, format!("invalid or oversized regex: {error}")),
        }
    } else { None };
    // Earlier results in this transaction counted the same immutable bytes.
    // Reuse only an identical scan origin or its exact non-overlapping cursor;
    // an arbitrary offset inside a previous match changes matching semantics.
    // Cross-call reuse follows authentication, expiration and ownership checks
    // in the snapshot loader. Counts are keyed to the authenticated bytes, not
    // a mutable filename or provider-supplied canonical identity alone.
    let retained_digest = metadata.retained_sha256.as_ref().or_else(|| {
        (metadata.capture_complete && metadata.retained_bytes == metadata.canonical_bytes)
            .then_some(&metadata.canonical_sha256)
    });
    let cache_key = retained_digest.filter(|_| !regex && metadata.version != 0).map(|digest| ExactReuseKey {
        operation: "artifact.literal_search_count.v1",
        inputs: (query.clone(), start_byte),
        source_revision: (metadata.artifact_id.clone(), digest.clone(), metadata.retained_bytes),
        backend: "authenticated_snapshot", configuration: case_insensitive,
    });
    let known_total = previous_results.iter().rev().find_map(|previous| {
        let ToolOutputSelector::Search {
            query: previous_query,
            regex: previous_regex,
            case_insensitive: previous_case,
            start_byte: previous_start,
            ..
        } = &previous.selector else {
            return None;
        };
        if previous.status != ToolOutputSelectorStatus::Ok
            || regex || *previous_regex
            || previous_query != &query
            || *previous_case != case_insensitive
        {
            return None;
        }
        let value = previous.value.as_ref()?;
        if value["match_count_complete"] == false {
            return None;
        }
        if *previous_start == start_byte {
            value["total_matches"].as_u64().and_then(|count| usize::try_from(count).ok())
        } else if matches!(previous.continuation.as_ref(), Some(ToolOutputSelector::Search { start_byte: next, .. }) if *next == start_byte) {
            value["remaining_match_count"].as_u64().and_then(|count| usize::try_from(count).ok())
        } else {
            None
        }
    }).or_else(|| cache_key.as_ref().and_then(|key| {
        search_count_cache().get(key).map(|count| *count)
    }));
    let mut total_matches = known_total.unwrap_or(0);
    let mut indexed_matches = Vec::with_capacity(max_results);
    let mut cursor = 0;
    let mut match_count_complete = true;
    while known_total != Some(0) {
        if selection_cancelled(cancellation) {
            return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
        }
        let found = if let Some(compiled) = &compiled {
            let hit = if let Some(filter) = &mut candidates {
                match filter.find(compiled, snapshot, search_offset + cursor, cancellation) {
                    Ok(hit) => hit,
                    Err(message) => return invalid_selector_result(selector, message),
                }
            } else {
                compiled.find_at(snapshot, search_offset + cursor).map(|m| (m.start(), m.end()))
            };
            hit.map(|(start, end)| (start - search_offset, end - search_offset))
        } else {
            let found = find_literal_search_match(
                &search_bytes[cursor..], query_bytes, case_insensitive, cancellation,
            );
            found.map(|offset| (cursor + offset, cursor + offset + query_bytes.len()))
        };
        let Some((relative_match_start, relative_match_end)) = found else { break };
        if relative_match_start == relative_match_end {
            return invalid_selector_result(selector, "zero-width regex matches are unsupported; use a pattern that consumes bytes");
        }
        cursor = relative_match_end;
        let match_start = search_offset.saturating_add(relative_match_start);
        let match_end = search_offset.saturating_add(relative_match_end);
        if known_total.is_none() {
            total_matches = total_matches.saturating_add(1);
        }
        if indexed_matches.len() < max_results {
            indexed_matches.push((match_start, match_end));
        } else if regex || !exact_match_count {
            match_count_complete = false;
            break;
        }
        if known_total.is_some() && indexed_matches.len() == max_results {
            break;
        }
    }

    if selection_cancelled(cancellation) {
        return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
    }
    if match_count_complete && let Some(key) = cache_key.as_ref() {
        remember_search_count(key.clone(), total_matches);
    }
    let remember_continuation = |result: &ToolOutputSelectorResult| {
        if let (Some(key), Some(ToolOutputSelector::Search { start_byte, .. }), Some(value)) =
            (cache_key.as_ref(), result.continuation.as_ref(), result.value.as_ref())
            && value["match_count_complete"] != false
            && let Some(count) = value["remaining_match_count"].as_u64().and_then(|count| usize::try_from(count).ok())
        {
            let mut key = key.clone(); key.inputs.1 = *start_byte;
            remember_search_count(key, count);
        }
    };

    // Item sections are retained with the immutable snapshot. Resolve each
    // discovered hit once, before fitting/presenting prefixes of this page.
    let enrichment_available = !enclosing
        || metadata
            .sections
            .iter()
            .any(|section| (section.id == "_code_index" || section.id == "outline")
                && section.value.as_ref().is_some_and(|value| value["parse_complete"] != false));
    let contexts = indexed_matches.iter().map(|&(match_start, match_end)| {
        let line = metadata.line_starts.partition_point(|start| *start <= match_start as u64).max(1);
        let end_line = metadata.line_starts.partition_point(|start| *start <= match_end.saturating_sub(1) as u64).max(line);
        let mut start = line.saturating_sub(context_lines).max(1);
        let mut end = end_line.saturating_add(context_lines).min(metadata.line_starts.len());
        let mut enclosing_item = None;
        if enclosing && let Some((section, range)) = metadata.sections.iter()
            .filter(|section| section.id.starts_with("code:"))
            .filter_map(|section| section.canonical_range.map(|range| (section, range)))
            .filter(|(_, range)| range.start <= match_start as u64 && match_end as u64 <= range.end)
            .min_by_key(|(_, range)| range.len())
        {
            start = start.min(metadata.line_starts.partition_point(|offset| *offset <= range.start).max(1));
            end = end.max(metadata.line_starts.partition_point(|offset| *offset < range.end).max(1));
            // New snapshots retain identity on each range rather than
            // serializing the directory for searches. Old snapshots still
            // recover identity from their retained outline.
            enclosing_item = section.value.as_ref()
                .and_then(|value| value.get("_code_identity"))
                .cloned()
                .or_else(|| metadata.sections.iter()
                .filter(|page| page.id == "outline" || page.id.starts_with("outline:"))
                .filter_map(|page| page.value.as_ref()?.get("items")?.as_array())
                .flatten()
                .find(|item| item["id"] == section.id.as_str())
                .map(|item| {
                    let mut identity = serde_json::json!({"qualified_name": item["qualified_name"], "kind": item["kind"],
                        "start_line": item["start_line"], "end_line": item["end_line"]});
                    // Preserve the same parser uncertainty as symbol selectors,
                    // including when this search reuses an immutable snapshot.
                    if item["syntax_error"] == true {
                        identity["syntax_error"] = Value::Bool(true);
                    }
                    identity
                }));
        }
        (line, end_line, start, end, enclosing_item)
    }).collect::<Vec<_>>();
    let build_result = |matches_returned: usize| {
        let mut matches = Vec::with_capacity(matches_returned);
        let mut ranges = Vec::with_capacity(matches_returned);
        for (
            (match_start, match_end),
            (line, end_line, context_start, context_end, enclosing_item),
        ) in indexed_matches
            .iter()
            .copied()
            .zip(&contexts)
            .take(matches_returned)
        {
            let mut record = serde_json::json!({
                "line": line,
                "end_line": end_line,
                "start_byte": match_start,
                "end_byte": match_end,
            });
            if let Some(item) = enclosing_item {
                record["enclosing_item"] = item.clone();
            }
            matches.push(record);
            ranges.push((*context_start, *context_end));
        }
        let child_selectors = normalize_line_ranges(ranges)
            .into_iter()
            .map(|(start, end)| ToolOutputSelector::Lines { start, end })
            .collect::<Vec<_>>();

        let remaining_match_count = total_matches.saturating_sub(matches_returned);
        let continuation = (remaining_match_count > 0).then(|| ToolOutputSelector::Search {
            query: query.clone(),
            regex,
            enclosing,
            exact_match_count,
            case_insensitive,
            start_byte: indexed_matches
                .get(..matches_returned)
                .and_then(|delivered| delivered.last())
                .map(|(_, end)| *end as u64)
                .unwrap_or(start_byte),
            max_results,
            context_lines,
        });
        let mut result =
            ToolOutputSelectorResult::state(selector.clone(), ToolOutputSelectorStatus::Ok);
        result.complete = matches_returned == indexed_matches.len() && enrichment_available;
        result.value = Some(serde_json::json!({
            "query": query,
            "start_byte": start_byte,
            "coverage_complete": metadata.capture_complete && metadata.complete && metadata.unavailable_ranges.is_empty(),
            "total_matches": total_matches,
            "matches_returned": matches_returned,
            "remaining_match_count": remaining_match_count,
            "search_exhausted": remaining_match_count == 0,
            "matches": matches,
            "hydrated_ranges": [],
        }));
        if matches_returned < indexed_matches.len() && let Some(value) = result.value.as_mut() {
            value["page_shortened"] = Value::Bool(true);
        }
        if let Some(value) = result.value.as_mut() {
            if regex {
                value["regex"] = Value::Bool(true);
            }
            if regex || !exact_match_count {
                value["match_count_complete"] = Value::Bool(match_count_complete);
            }
        }
        if enclosing && let Some(value) = result.value.as_mut() {
            value["enclosing_complete"] = Value::Bool(enrichment_available);
        }
        result.child_selectors = child_selectors;
        result.continuation = continuation;
        result.message = match remaining_match_count > 0 {
            true => Some(
                "more matches are available; exact context for this page is already hydrated and continuation advances to the next page"
                    .to_string(),
            ),
            false => None,
        };
        if !enrichment_available {
            result.message = Some("Enclosing enrichment unavailable: this snapshot has no retained item sections. Ordinary search evidence is returned; it is not a complete enclosing item.".into());
        }
        result
    };

    let owned_cost;
    let previous_cost = match previous_cost {
        Some(cost) => cost,
        None => {
            owned_cost = SelectorResponseCost::new(metadata, previous_results);
            &owned_cost
        }
    };
    let finish_search = |mut candidate: ToolOutputSelectorResult, parts: Vec<SearchHydration>| {
        if let Some(value) = candidate.value.as_mut() {
            value["hydrated_ranges"] = Value::Array(parts.into_iter()
                .map(|part| part.materialize(snapshot)).collect());
        }
        remember_continuation(&candidate);
        candidate
    };
    let fits = |candidate: &ToolOutputSelectorResult, body_bytes: usize| {
        let serialized = serde_json::to_vec(candidate)
            .map_or(usize::MAX, |bytes| bytes.len().saturating_add(body_bytes));
        match budget {
            SearchBudget::ResponseTokens(ceiling) => previous_cost.with_next(
                SelectorPartCost {
                    serialized: TokenCountEstimate::from_byte_count(serialized),
                    successful: candidate.status == ToolOutputSelectorStatus::Ok,
                    complete: candidate.complete,
                }, metadata.complete,
            ).tokens() <= ceiling,
            SearchBudget::SelectorBytes(ceiling) => serialized <= ceiling,
        }
    };
    let wire_ceiling = match budget {
        SearchBudget::ResponseTokens(ceiling) => codex_utils_string::approx_bytes_for_tokens(ceiling),
        SearchBudget::SelectorBytes(ceiling) => ceiling,
    };
    let mut delivered = Vec::new();
    for prior in previous_results.iter().filter(|prior| prior.status == ToolOutputSelectorStatus::Ok) {
        if let Some(range) = prior.canonical_range
            && prior.text.is_some()
        {
            delivered.push((range.start, range.end));
        }
        if prior.selector.is_search()
            && let Some(ranges) = prior.value.as_ref().and_then(|value| value["hydrated_ranges"].as_array())
        {
            delivered.extend(ranges.iter().filter_map(|range| {
                if !range["text"].is_string() { return None; }
                Some((range["canonical_range"]["start"].as_u64()?, range["canonical_range"]["end"].as_u64()?))
            }));
        }
    }
    // Prefer the widest body at a shared start; never merge adjacent bodies
    // into a range a consumer cannot resolve from a single body.
    delivered.sort_unstable_by_key(|&(start, end)| (start, std::cmp::Reverse(end)));
    let mut body_costs = BTreeMap::new();
    let mut fallback = None;
    // Merging adjacent line ranges can change the frame cost, so examine
    // prefixes in descending order rather than assuming monotonic size.
    for count in (1..=indexed_matches.len()).rev() {
        if selection_cancelled(cancellation) {
            return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
        }
        let mut candidate = build_result(count);
        let mut planned = Vec::<SearchHydration>::new();
        let mut missing = Vec::new();
        let mut remaining = source_bytes as u64;
        let mut extra = 0usize;
        for child in &candidate.child_selectors {
            if selection_cancelled(cancellation) {
                return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
            }
            let Some(range) = selector_range_and_children(child, metadata).ok().and_then(|entry| entry.0)
            else {
                missing.push(child.clone());
                continue;
            };
            let Some(parts) = price_search_hydration(
                child, range, &delivered, snapshot, wire_ceiling.saturating_sub(extra), remaining,
                &mut body_costs,
            ) else {
                missing.push(ToolOutputSelector::Bytes { start: range.start, end: range.end });
                continue;
            };
            for part in parts {
                remaining = remaining.saturating_sub(part.source_bytes());
                extra = extra.saturating_add(part.serialized_bytes)
                    .saturating_add(usize::from(!planned.is_empty()));
                planned.push(part);
            }
        }
        if !missing.is_empty() {
            mark_missing_search_context(&mut candidate, &missing);
        }
        if fits(&candidate, extra) {
            if missing.is_empty() || !planned.is_empty() {
                return finish_search(candidate, planned);
            }
            if fallback.is_none() {
                fallback = Some((candidate, planned));
            }
            continue;
        }
        if fallback.is_none() {
            let mut coordinates = build_result(count);
            let missing = coordinates.child_selectors.iter().map(|child| {
                match selector_range(child, metadata) {
                    Ok(Some(range)) => ToolOutputSelector::Bytes { start: range.start, end: range.end },
                    _ => child.clone(),
                }
            }).collect::<Vec<_>>();
            mark_missing_search_context(&mut coordinates, &missing);
            if fits(&coordinates, 0) {
                fallback = Some((coordinates, Vec::new()));
            }
        }
    }
    if let Some((candidate, planned)) = fallback {
        return finish_search(candidate, planned);
    }
    let mut result = build_result(0);
    if !indexed_matches.is_empty() {
        result.status = ToolOutputSelectorStatus::SelectorTooLarge;
        result.message = Some("Match record exceeds this budget; no matches delivered and the search cursor has not advanced.".to_string());
    }
    remember_continuation(&result);
    result
}

/// Keep the original exact child directory for direct consumers, and expose
/// only undelivered context to the recovery continuation owner.
fn mark_missing_search_context(result: &mut ToolOutputSelectorResult, missing: &[ToolOutputSelector]) {
    if missing.is_empty() { return; }
    result.complete = false;
    if let Some(value) = result.value.as_mut() {
        value["missing_context"] = serde_json::json!(missing);
        if value.get("enclosing_complete").is_some() {
            value["enclosing_complete"] = Value::Bool(false);
        }
    }
    result.message = Some("Match coordinates delivered; some context exceeds this budget. Read missing_context for exact context; the search continuation starts after the delivered matches.".into());
}

fn too_large_result(
    selector: ToolOutputSelector,
    range: CanonicalByteRange,
    child_selectors: Vec<ToolOutputSelector>,
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    token_ceiling: usize,
) -> ToolOutputSelectorResult {
    let chunk_bytes = largest_fitting_byte_prefix(
        &metadata.artifact_id,
        metadata.canonical_bytes,
        range,
        snapshot,
        token_ceiling,
    );
    let mut children = Vec::new();
    if chunk_bytes != 0 {
        children.push(ToolOutputSelector::Bytes {
            start: range.start,
            end: range.start.saturating_add(chunk_bytes).min(range.end),
        });
    }
    children.extend(child_selectors);
    let mut result = ToolOutputSelectorResult {
        selector,
        status: ToolOutputSelectorStatus::SelectorTooLarge,
        complete: false,
        exact_bytes: Some(range.len()),
        canonical_range: Some(range),
        text: None,
        value: None,
        data_base64: None,
        // A uniform plan is a promise that every chunk it names can be read.
        // Advertise one only where that is verified; otherwise the recomputed
        // continuation is the honest answer, and the field already permits it.
        subdivision_plan: verified_subdivision_plan(range, chunk_bytes),
        child_selectors: children,
        continuation: None,
        message: Some(
            "exact selector exceeds the bounded response; retry only with continuation or child_selectors, never the parent selector"
                .to_string(),
        ),
    };
    result.continuation = result.child_selectors.first().cloned();
    // The first child is the existing continuation and must survive even if
    // its metadata alone is above this fragment ceiling. Size the frame once,
    // then each additional child once; removing a suffix cannot affect either.
    let children = std::mem::take(&mut result.child_selectors);
    if !children.is_empty() {
        let mut size = SelectorResponseCost::new(metadata, &[])
            .with_next(selector_serialized_cost(&result), metadata.complete)
            .add_delimited(TokenCountEstimate::new(",\"child_selectors\":[]"));
        for child in children {
            let member = serde_json::to_string(&child)
                .map_or(usize::MAX, |encoded| encoded.len());
            size = size.add_delimited(TokenCountEstimate::from_byte_count(
                member.saturating_add(usize::from(!result.child_selectors.is_empty())),
            ));
            if !result.child_selectors.is_empty() && size.tokens() > token_ceiling {
                break;
            }
            result.child_selectors.push(child);
        }
    }
    result
}

/// A uniform subdivision plan, but only where its guarantees hold.
///
/// The plan claims every chunk of `chunk_bytes` in `range` can be drained, and
/// the auto-drain path only accepts a plan that stays inside its own limits.
/// Advertising one outside them — 265 chunks of 278 bytes, in the case that
/// motivated this — costs a round trip per chunk and never completes.
fn verified_subdivision_plan(
    range: CanonicalByteRange,
    chunk_bytes: u64,
) -> Option<ByteSubdivisionPlan> {
    if range.is_empty() || chunk_bytes == 0 || range.len() > MAX_AUTOMATIC_SUBDIVISION_BYTES {
        return None;
    }
    let chunk_count = range.len().div_ceil(chunk_bytes);
    if chunk_count > MAX_AUTOMATIC_SUBDIVISIONS {
        return None;
    }
    Some(ByteSubdivisionPlan {
        range,
        chunk_bytes,
        chunk_count,
        selector_kind: "bytes".to_string(),
    })
}

fn successful_exact_selector_result(
    selector: ToolOutputSelector,
    range: CanonicalByteRange,
    children: Vec<ToolOutputSelector>,
    bytes: &[u8],
) -> ToolOutputSelectorResult {
    if matches!(selector, ToolOutputSelector::Bytes { .. }) {
        return successful_byte_selector_result(range, bytes);
    }
    let mut result =
        ToolOutputSelectorResult::state(selector.clone(), ToolOutputSelectorStatus::Ok);
    result.complete = true;
    result.exact_bytes = Some(range.len());
    result.canonical_range = Some(range);
    result.child_selectors = children;
    match &selector {
        ToolOutputSelector::JsonPointer { .. } => {
            result.value = serde_json::from_slice(bytes).ok();
            if result.value.is_none() {
                result.data_base64 = Some(BASE64_STANDARD.encode(bytes));
            } else {
                // Every direct child is already addressable from the complete
                // value and parent pointer. Repeating a potentially unbounded
                // address list can spill an otherwise fitting JSON selection.
                // Directory-only and incomplete results still need their lists.
                result.child_selectors.clear();
            }
        }
        ToolOutputSelector::Tail { .. } | ToolOutputSelector::Lines { .. } | ToolOutputSelector::Section { .. } => {
            match std::str::from_utf8(bytes) {
                Ok(text) => result.text = Some(text.to_string()),
                Err(_) => result.data_base64 = Some(BASE64_STANDARD.encode(bytes)),
            }
        }
        ToolOutputSelector::Bytes { .. } | ToolOutputSelector::Search { .. } | ToolOutputSelector::Structured { .. } => unreachable!(),
    }
    result
}

/// Recovery for an absent JSON pointer. Every present ancestor of a requested
/// pointer is indexed, so the deepest one and its actual member addresses turn
/// a guessed path into one corrected selector. Names only; never value previews.
fn json_pointer_miss_hint(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    pointer: &str,
) -> Option<String> {
    const LISTED: usize = 24;
    const CLOSEST: usize = 3;
    const MAX_LISTED_NAME_BYTES: usize = 96;

    #[derive(Default)]
    struct Members {
        count: usize,
        listed: Vec<String>,
        closest: Vec<(usize, String)>,
    }

    struct MemberVisitor<'a> {
        wanted: &'a str,
        edit_limit: usize,
    }

    impl<'de> serde::de::Visitor<'de> for MemberVisitor<'_> {
        type Value = Members;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object or array")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
            let mut members = Members::default();
            while let Some((name, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                members.count += 1;
                if name.len() > MAX_LISTED_NAME_BYTES {
                    continue;
                }
                if members.listed.len() < LISTED {
                    members.listed.push(name.clone());
                }
                // Case and containment slips first, then small edit distances.
                let lower = name.to_lowercase();
                let rank = if lower == self.wanted {
                    Some(0)
                } else if self.wanted.len() >= 3
                    && (lower.contains(self.wanted) || self.wanted.contains(&lower))
                {
                    Some(1)
                } else {
                    bounded_edit_distance(&lower, self.wanted, self.edit_limit)
                        .map(|distance| 1 + distance)
                };
                if let Some(rank) = rank {
                    // Equal ranks keep encounter order. Retain only candidates
                    // that can appear in the result, even for huge objects.
                    let position = members.closest.partition_point(|(old, _)| *old <= rank);
                    if position < CLOSEST {
                        if members.closest.len() == CLOSEST {
                            members.closest.pop();
                        }
                        members.closest.insert(position, (rank, name));
                    }
                }
            }
            Ok(members)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Members, A::Error> {
            let mut members = Members::default();
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                members.count += 1;
            }
            Ok(members)
        }
    }

    let mut end = pointer.len();
    let (parent, range) = loop {
        end = pointer[..end].rfind('/')?;
        if let Some(range) = metadata.json_pointers.range(&pointer[..end]) {
            break (&pointer[..end], range);
        }
    };
    let missing = pointer[end + 1..]
        .split('/')
        .next()
        .unwrap_or_default()
        .replace("~1", "/")
        .replace("~0", "~");
    let quoted = |value: &str| serde_json::to_string(value).unwrap_or_default();
    let owner = if parent.is_empty() {
        "the document root".to_string()
    } else {
        format!("the deepest present ancestor {}", quoted(parent))
    };
    let text = std::str::from_utf8(validated_snapshot_range(snapshot, range).ok()?).ok()?;
    let text = text.trim_start();
    let array = text.starts_with('[');
    if !array && !text.starts_with('{') {
        return Some(format!(
            "{owner} is a scalar value, so it has no member {}",
            quoted(&missing)
        ));
    }
    let wanted = missing.to_lowercase();
    let edit_limit = (wanted.chars().count() / 3).clamp(1, 3);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let Members {
        count,
        listed,
        closest,
    } = serde::Deserializer::deserialize_any(
        &mut deserializer,
        MemberVisitor {
            wanted: &wanted,
            edit_limit,
        },
    )
    .ok()?;
    deserializer.end().ok()?;
    if array {
        let position = missing.parse::<usize>().ok().filter(|_| missing == "0" || !missing.starts_with('0'));
        return Some(match (count, position) {
            (0, _) => format!("{owner} is an empty array"),
            (_, Some(position)) if position >= count => format!(
                "{owner} is an array of {count} elements, so index {position} is past its end; valid members are {} through {}",
                quoted(&format!("{parent}/0")), quoted(&format!("{parent}/{}", count - 1)),
            ),
            _ => format!(
                "{owner} is an array of {count} elements; arrays are addressed by decimal index, {} through {}",
                quoted(&format!("{parent}/0")), quoted(&format!("{parent}/{}", count - 1)),
            ),
        });
    }
    if count == 0 {
        return Some(format!("{owner} is an empty object"));
    }
    let address = |name: &str| quoted(&format!("{parent}/{}", name.replace('~', "~0").replace('/', "~1")));
    let closest = closest.iter().map(|(_, name)| address(name)).collect::<Vec<_>>();
    let listed = listed.iter().map(|name| address(name)).collect::<Vec<_>>();
    let omitted = count - listed.len();
    Some(format!(
        "{owner} is an object with {} member{}{}; members: {}{}",
        count,
        if count == 1 { "" } else { "s" },
        if closest.is_empty() { String::new() } else { format!("; closest: {}", closest.join(", ")) },
        listed.join(", "),
        if omitted == 0 { String::new() } else { format!(", … (+{omitted} more)") },
    ))
}

/// Levenshtein distance when it is at most `limit`; short names only.
fn bounded_edit_distance(left: &str, right: &str, limit: usize) -> Option<usize> {
    // A 65th character suffices to reject an input outside the ranking limit.
    let left = left.chars().take(65).collect::<Vec<_>>();
    let right = right.chars().take(65).collect::<Vec<_>>();
    if left.len().abs_diff(right.len()) > limit || left.len() > 64 || right.len() > 64 {
        return None;
    }
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    for (row, left_char) in left.iter().enumerate() {
        let mut current = vec![row + 1; right.len() + 1];
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != right_char);
            current[column + 1] = substitution.min(previous[column + 1] + 1).min(current[column] + 1);
        }
        previous = current;
    }
    previous.last().copied().filter(|distance| *distance <= limit)
}

fn exact_selector_result(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: ToolOutputSelector,
) -> ToolOutputSelectorResult {
    if matches!(selector, ToolOutputSelector::JsonPointer { .. })
        && metadata.json_pointers.is_empty()
    {
        return invalid_selector_result(
            selector,
            "JSON semantic addresses are unavailable for this selection; raw snapshot bytes and sibling selections remain available",
        );
    }
    if matches!(selector, ToolOutputSelector::Lines { .. }) && metadata.line_starts.is_empty() {
        return invalid_selector_result(
            selector,
            "line indexing exceeds its bounded representation; exact byte selectors remain available",
        );
    }
    let (range, children, directory_value) = match selector_range_and_children(&selector, metadata)
    {
        Ok(result) => result,
        Err(status) => {
            let hint = match (&selector, status) {
                (ToolOutputSelector::JsonPointer { pointer }, ToolOutputSelectorStatus::NotFound) => {
                    json_pointer_miss_hint(metadata, snapshot, pointer)
                }
                _ => None,
            };
            let mut result = ToolOutputSelectorResult::state(selector, status);
            result.message = Some(match status {
                ToolOutputSelectorStatus::NotFound => match hint {
                    Some(hint) => format!("selector was not found; {hint}"),
                    None => "selector was not found".to_string(),
                },
                _ => "selector is invalid for this artifact".to_string(),
            });
            return result;
        }
    };
    let Some(range) = range else {
        let mut result = ToolOutputSelectorResult::state(selector, ToolOutputSelectorStatus::Ok);
        result.complete = true;
        result.value = directory_value;
        result.child_selectors = children;
        return result;
    };
    let bytes = match validated_snapshot_range(snapshot, range) {
        Ok(bytes) => bytes,
        Err(err) => {
            let mut result =
                ToolOutputSelectorResult::state(selector, ToolOutputSelectorStatus::Invalid);
            result.exact_bytes = Some(range.len());
            result.canonical_range = Some(range);
            result.message = Some(err.for_model());
            return result;
        }
    };
    successful_exact_selector_result(selector, range, children, bytes)
}

// Price the real JSON envelope and the borrowed exact body independently.
// Normalization probes and rejected selections never copy or encode the body.
fn exact_script_fragment_price(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: &ToolOutputSelector,
    budget: usize,
) -> Option<(CanonicalByteRange, bool)> {
    if !matches!(selector,
        ToolOutputSelector::Bytes { .. } | ToolOutputSelector::Lines { .. } | ToolOutputSelector::Section { .. }
    ) {
        return None;
    }
    let (range, children, _) = selector_range_and_children(selector, metadata).ok()?;
    let range = range?;
    let bytes = validated_snapshot_range(snapshot, range).ok()?;
    if bytes.len() > budget {
        return Some((range, false));
    }
    let mut frame = successful_exact_selector_result(selector.clone(), range, children, &[]);
    let utf8 = std::str::from_utf8(bytes).is_ok();
    if !utf8 {
        frame.text = None;
        frame.data_base64 = Some(String::new());
    }
    let envelope = serde_json::to_vec(&frame).ok()?.len();
    let remaining = budget.saturating_sub(envelope);
    let fits = envelope <= budget && if utf8 {
        let mut wire_bytes = bytes.len();
        bytes.iter().all(|byte| {
            wire_bytes += match byte {
                b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 1,
                0..=31 => 5,
                _ => 0,
            };
            wire_bytes <= remaining
        })
    } else {
        bytes.len().div_ceil(3).saturating_mul(4) <= remaining
    };
    Some((range, fits))
}

/// Returns the lexical range only when the compact semantic value and its
/// selector frame cannot fit. Whitespace and escapes may shrink on delivery.
fn oversized_json_selection(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: &ToolOutputSelector,
    selector_bytes: usize,
    cancellation: Option<&CancellationToken>,
) -> Option<CanonicalByteRange> {
    if !matches!(selector, ToolOutputSelector::JsonPointer { .. }) {
        return None;
    }
    let range = selector_range(selector, metadata).ok()??;
    let bytes = validated_snapshot_range(snapshot, range).ok()?;
    let mut frame = ToolOutputSelectorResult::state(selector.clone(), ToolOutputSelectorStatus::Ok);
    frame.complete = true;
    frame.exact_bytes = Some(range.len());
    frame.canonical_range = Some(range);
    frame.value = Some(Value::Null);
    let overhead = serde_json::to_vec(&frame).ok()?.len().saturating_sub(4);
    let cancelled = || selection_cancelled(cancellation);
    selective_json::semantic_bytes_exceed(
        bytes,
        selector_bytes.saturating_sub(overhead),
        cancellation.map(|_| &cancelled as &dyn Fn() -> bool),
    ).then_some(range)
}

fn json_overflow_children(
    snapshot: &[u8],
    range: CanonicalByteRange,
    selector: &ToolOutputSelector,
    token_ceiling: usize,
    cancellation: Option<&CancellationToken>,
) -> Vec<ToolOutputSelector> {
    let ToolOutputSelector::JsonPointer { pointer } = selector else {
        return Vec::new();
    };
    let Ok(bytes) = validated_snapshot_range(snapshot, range) else {
        return Vec::new();
    };
    let mut remaining = codex_utils_string::approx_bytes_for_tokens(token_ceiling).min(2 * 1024 * 1024);
    let mut pointers = Vec::new();
    let cancelled = || selection_cancelled(cancellation);
    let cancelled = cancellation.map(|_| &cancelled as &dyn Fn() -> bool);
    let _ = selective_json::for_each_child(bytes, remaining, cancelled, |key| {
        if key.len().saturating_add(pointer.len()) > remaining || pointers.len() == 4_096 {
            return false;
        }
        let child = ToolOutputSelector::JsonPointer {
            pointer: selective_json::child_pointer(pointer, key),
        };
        let charge = serde_json::to_vec(&child).map_or(usize::MAX, |bytes| bytes.len().saturating_add(1));
        if charge > remaining {
            return false;
        }
        remaining -= charge;
        pointers.push(child);
        true
    });
    if bytes.starts_with(b"{") {
        pointers.sort_unstable_by(|left, right| match (left, right) {
            (ToolOutputSelector::JsonPointer { pointer: left }, ToolOutputSelector::JsonPointer { pointer: right }) => left.cmp(right),
            _ => std::cmp::Ordering::Equal,
        });
    }
    pointers
}

fn internally_drain_exact_subdivisions(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    original: &ToolOutputSelectorResult,
    token_ceiling: usize,
) -> Option<ToolOutputSelectorResult> {
    let plan = original.subdivision_plan.clone()?;
    if plan.selector_kind != "bytes"
        || plan.chunk_bytes == 0
        || plan.chunk_count == 0
        || plan.chunk_count > MAX_AUTOMATIC_SUBDIVISIONS
        || plan.range.len() > MAX_AUTOMATIC_SUBDIVISION_BYTES
        || plan.range.len().div_ceil(plan.chunk_bytes) != plan.chunk_count
    {
        return None;
    }
    let (range, children, _) = if matches!(original.selector, ToolOutputSelector::Tail { .. }) {
        (original.canonical_range, original.child_selectors.clone(), None)
    } else {
        selector_range_and_children(&original.selector, metadata).ok()?
    };
    if range != Some(plan.range) {
        return None;
    }
    // Every validated subdivision is contiguous in this same immutable source.
    // The checked count/width above defines that exact partition; validating
    // its complete range proves every child without reconstructing a Vec.
    let bytes = validated_snapshot_range(snapshot, plan.range).ok()?;
    if oversized_json_selection(
        metadata,
        snapshot,
        &original.selector,
        codex_utils_string::approx_bytes_for_tokens(token_ceiling),
        None,
    ).is_some() {
        return None;
    }
    let mut completed =
        successful_exact_selector_result(original.selector.clone(), plan.range, children, bytes);
    if matches!(original.selector, ToolOutputSelector::Tail { .. }) {
        completed.value = original.value.clone();
    }
    completed.subdivision_plan = Some(plan.clone());
    completed.message = Some(format!(
        "internally drained all {} deterministic byte subdivisions",
        plan.chunk_count
    ));
    Some(completed)
}

#[allow(clippy::too_many_arguments)]
fn select_logical_artifact(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selector: ToolOutputSelector,
    fragment_token_ceiling: usize,
    final_token_ceiling: usize,
    previous_results: &[ToolOutputSelectorResult],
    previous_cost: Option<&SelectorResponseCost>,
    structured_source_bytes: usize,
    structured_cache: Option<&structured::SnapshotRows>,
    cancellation: Option<&CancellationToken>,
) -> ToolOutputSelectorResult {
    if matches!(selector, ToolOutputSelector::Structured { .. }) {
        let owned_cost;
        let previous_cost = match previous_cost {
            Some(cost) => cost,
            None => {
                owned_cost = SelectorResponseCost::new(metadata, previous_results);
                &owned_cost
            }
        };
        // Like search, a page measures the whole response, including results
        // already selected in this transaction. Its projected JSON is also
        // charged against the caller's remaining source-byte budget, so that
        // budget shortens the page instead of discarding it.
        let coverage_complete = metadata.capture_complete
            && metadata.complete
            && metadata.unavailable_ranges.is_empty();
        return structured::select_snapshot(
            snapshot, &metadata.line_starts, structured_cache, selector, coverage_complete, cancellation, |frame| {
            let tokens = previous_cost
                .with_next(selector_serialized_cost(frame), metadata.complete)
                .tokens();
            let projected = frame
                .value
                .as_ref()
                .and_then(|value| serde_json::to_vec(value).ok())
                .map_or(usize::MAX, |value| value.len());
            codex_utils_string::approx_bytes_for_tokens(final_token_ceiling.saturating_sub(tokens))
                .min(structured_source_bytes.saturating_sub(projected))
        });
    }
    if selector.is_search() {
        return search_logical_artifact(
            (metadata, snapshot),
            selector,
            SearchBudget::ResponseTokens(final_token_ceiling),
            structured_source_bytes,
            previous_results,
            previous_cost,
            cancellation,
        );
    }
    if matches!(selector, ToolOutputSelector::JsonPointer { .. })
        && let Ok(Some(range)) = selector_range(&selector, metadata)
        && let Ok(bytes) = validated_snapshot_range(snapshot, range)
    {
        let mut individual = ReadToolOutputResult {
            artifact_id: metadata.artifact_id.clone(),
            canonical_sha256: metadata.canonical_sha256.clone(),
            canonical_bytes: metadata.canonical_bytes,
            retained_bytes: metadata.retained_bytes,
            capture_complete: metadata.capture_complete,
            complete: true,
            unavailable_ranges: Vec::new(),
            results: Vec::new(),
        };
        // The empty envelope says "failed"; adding one complete success says
        // "complete" (two more bytes), with no comma inside the results array.
        let envelope_bytes = serde_json::to_vec(&individual)
            .map_or(0, |bytes| bytes.len().saturating_add(2));
        let available = codex_utils_string::approx_bytes_for_tokens(final_token_ceiling)
            .saturating_sub(envelope_bytes);
        if oversized_json_selection(metadata, snapshot, &selector, available, cancellation).is_none()
            && !selection_cancelled(cancellation) {
            individual.results.push(successful_exact_selector_result(
                selector.clone(), range, Vec::new(), bytes,
            ));
            if response_fits_recovery_token_ceiling(&individual, final_token_ceiling)
                && let Some(result) = individual.results.pop()
            {
                return result;
            }
        }
        if selection_cancelled(cancellation) {
            return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
        }
        let children =
            json_overflow_children(snapshot, range, &selector, fragment_token_ceiling, cancellation);
        if selection_cancelled(cancellation) {
            return invalid_selector_result(selector, RECOVERY_SELECTION_CANCELLED);
        }
        return too_large_result(selector, range, children, metadata, snapshot, fragment_token_ceiling);
    }
    // Exact text and base64 cannot serialize to fewer bytes than their source.
    // Validate the range before this lower-bound rejection.
    if !matches!(selector, ToolOutputSelector::JsonPointer { .. })
        && let Ok((Some(range), children, _)) = selector_range_and_children(&selector, metadata)
        && validated_snapshot_range(snapshot, range).is_ok()
        && range.len() > (final_token_ceiling as u64).saturating_mul(4)
    {
        return too_large_result(selector, range, children, metadata, snapshot, fragment_token_ceiling);
    }
    let mut result = if matches!(selector, ToolOutputSelector::Tail { .. }) {
        snapshot_tail_result(&selector, snapshot, structured_source_bytes)
    } else {
        exact_selector_result(metadata, snapshot, selector.clone())
    };
    let range = result.canonical_range;
    let children = result.child_selectors.clone();
    let individual = ReadToolOutputResult {
        artifact_id: metadata.artifact_id.clone(),
        canonical_sha256: metadata.canonical_sha256.clone(),
        canonical_bytes: metadata.canonical_bytes,
        retained_bytes: metadata.retained_bytes,
        capture_complete: metadata.capture_complete,
        complete: result.status == ToolOutputSelectorStatus::Ok && result.complete,
        unavailable_ranges: Vec::new(),
        results: vec![result.clone()],
    };
    if result.status == ToolOutputSelectorStatus::Ok
        // Try the whole exact selection under the unchanged final ceiling
        // before paying for display-sized fragments and reconstruction.
        && !response_fits_recovery_token_ceiling(&individual, final_token_ceiling)
        && let Some(range) = range
    {
        let value = matches!(selector, ToolOutputSelector::Tail { .. }).then(|| result.value.clone()).flatten();
        result = too_large_result(
            selector,
            range,
            children,
            metadata,
            snapshot,
            fragment_token_ceiling,
        );
        result.value = value;
    }
    result
}


/// Host-side exact read for transformations of retained evidence. Reuses the
/// selector reader's identity, confinement, integrity, and writer-lock checks;
/// unlike a model projection it must reject any incomplete source.
pub async fn read_complete_canonical_snapshot(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadToolOutputError> {
    let id = artifact_id
        .parse::<ToolOutputArtifactId>()
        .map_err(|_| ReadToolOutputError::InvalidArtifactId)?;
    if id.to_string() != artifact_id {
        return Err(ReadToolOutputError::InvalidArtifactId);
    }
    let path = codex_home
        .join("tool-output")
        .join(thread_id)
        .join(format!("{id}.log"));
    let failure = observe_canonical_retention(&path)?;
    tokio::task::spawn_blocking(move || {
        let (metadata, snapshot, _family_lease) = read_with_canonical_retention_failure(
            load_logical_metadata_with_snapshot(&path, id), failure,
            |(metadata, _, _)| metadata.version == LOGICAL_ARTIFACT_METADATA_VERSION,
        )?;
        if metadata.version == 0
            || !metadata.capture_complete
            || !metadata.complete
            || metadata.canonical_bytes != metadata.retained_bytes
            || !metadata.unavailable_ranges.is_empty()
            || metadata.canonical_bytes > max_bytes as u64
        {
            return Err(ReadToolOutputError::InvalidRange(
                "source artifact is incomplete or exceeds the host transformation limit"
                    .to_string(),
            ));
        }
        snapshot.map_or_else(|| load_validated_logical_snapshot(&path, &metadata), Ok)
    })
    .await
    .map_err(|err| ReadToolOutputError::Io(format!("failed to read artifact: {err}")))?
}



pub async fn read_tool_output_selectors_with_ceiling_and_reuse(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
) -> Result<(ReadToolOutputResult, bool), ReadToolOutputError> {
    let snapshot = load_tool_output_snapshot(codex_home, thread_id, artifact_id).await?;
    let result = snapshot.select(selectors, token_ceiling).await?;
    Ok((result, false))
}

/// One authenticated immutable observation. Cross-call reuse is permitted only
/// while an OS-enforced lease pins the complete family and its namespace;
/// ordinary mutable artifacts are authenticated anew on every call.
type SnapshotSelectionKey = ExactReuseKey<Vec<ToolOutputSelector>, (String, String), &'static str, (usize, usize)>;

pub struct ToolOutputSnapshot {
    metadata: LogicalArtifactMetadata,
    bytes: Vec<u8>,
    indexed_metadata: OnceLock<ValidatedJsonPointers>,
    json_syntax: selective_json::SnapshotJsonSyntax,
    structured_rows: structured::SnapshotRows,
    selections: ExactResultCache<SnapshotSelectionKey, ReadToolOutputResult>,
}

impl ToolOutputSnapshot {
    /// Original byte identity, independent of capture completeness or freshness.
    pub fn historical_authenticity(&self) -> &'static str {
        if self.metadata.version == 0 {
            "unverified"
        } else {
            "authenticated"
        }
    }

    pub fn page_selectors(
        &self,
        start: u64,
        end: u64,
        token_ceiling: usize,
    ) -> Vec<ToolOutputSelector> {
        bounded_page_selectors(
            &self.metadata.artifact_id,
            &self.bytes,
            start,
            end,
            token_ceiling,
        )
    }

    pub async fn select(
        self: &Arc<Self>,
        selectors: Vec<ToolOutputSelector>,
        token_ceiling: usize,
    ) -> Result<ReadToolOutputResult, ReadToolOutputError> {
        self.select_within_source_bytes(selectors, token_ceiling, usize::MAX)
            .await
    }

    /// `source_bytes` is the caller's max_bytes budget. Structured pages are
    /// shortened to its remainder after earlier results' in-order charges.
    pub async fn select_within_source_bytes(
        self: &Arc<Self>,
        selectors: Vec<ToolOutputSelector>,
        token_ceiling: usize,
        source_bytes: usize,
    ) -> Result<ReadToolOutputResult, ReadToolOutputError> {
        self.select_within_source_bytes_cancellable(selectors, token_ceiling, source_bytes, None).await
    }

    async fn select_within_source_bytes_cancellable(
        self: &Arc<Self>,
        selectors: Vec<ToolOutputSelector>,
        token_ceiling: usize,
        source_bytes: usize,
        cancellation: Option<CancellationToken>,
    ) -> Result<ReadToolOutputResult, ReadToolOutputError> {
        check_selection_cancelled(cancellation.as_ref())?;
        let snapshot = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let cancellation = cancellation.as_ref();
            check_selection_cancelled(cancellation)?;
            // Loading the snapshot rechecks custody/access and authenticates
            // its bytes (or a live OS-enforced immutable lease) before this
            // pure cache is reachable. Confine it to that observation: metadata
            // and structural indexes cannot change beneath a cached selection.
            // Cheap byte/line reads and unknown/incomplete sources execute normally.
            let key = (snapshot.metadata.version != 0
                && snapshot.metadata.complete && snapshot.metadata.capture_complete
                && selectors.iter().any(|selector| matches!(selector,
                    ToolOutputSelector::Search { .. } | ToolOutputSelector::Structured { .. }
                    | ToolOutputSelector::JsonPointer { .. } | ToolOutputSelector::Section { .. })))
                .then(|| ExactReuseKey {
                    operation: "artifact.selection.v1", inputs: selectors.clone(),
                    source_revision: (snapshot.metadata.artifact_id.clone(), snapshot.metadata.canonical_sha256.clone()),
                    backend: "authenticated_snapshot", configuration: (token_ceiling, source_bytes),
                });
            if let Some(result) = key.as_ref().and_then(|key| snapshot.selections.get(key)) {
                return Ok((*result).clone());
            }
            // Derive missing lexical addresses once per authenticated recovery
            // transaction, regardless of how the snapshot was first selected.
            let targeted;
            let pointers = if selectors
                .iter()
                .any(|selector| matches!(selector, ToolOutputSelector::JsonPointer { .. }))
            {
                if snapshot.bytes.len() <= 16 * 1024 {
                    Some(snapshot.indexed_metadata.get_or_init(|| {
                        ValidatedJsonPointers::new(&snapshot.metadata, &snapshot.bytes)
                    }))
                } else {
                    targeted = ValidatedJsonPointers::for_selectors_cancellable(
                        &snapshot.metadata, &snapshot.bytes, &selectors, cancellation,
                        Some(&snapshot.json_syntax),
                    );
                    Some(&targeted)
                }
            } else {
                None
            };
            let result = select_tool_output_snapshot_indexed(
                (&snapshot.metadata, &snapshot.bytes),
                selectors,
                token_ceiling,
                pointers,
                source_bytes,
                (snapshot.metadata.version != 0).then_some(&snapshot.structured_rows),
                cancellation,
            )?;
            check_selection_cancelled(cancellation)?;
            if let Some(key) = key && result.complete
                && let Ok(bytes) = serde_json::to_vec(&result)
                && bytes.len() <= 256 * 1024
            {
                let charge = bytes.len() + serde_json::to_vec(&key.inputs).map_or(0, |bytes| bytes.len());
                snapshot.selections.insert(key, Arc::new(result.clone()), charge);
            }
            Ok(result)
        })
        .await
        .map_err(|err| ReadToolOutputError::Io(format!("failed to select artifact: {err}")))?
    }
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
            if offset > parsed.canonical_bytes || parsed.selection_status() != "complete" {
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
            if metadata.version == 0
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

pub async fn load_tool_output_snapshot(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    load_tool_output_snapshot_with_limit(codex_home, thread_id, artifact_id, None).await
}

pub async fn load_tool_output_snapshot_cancellable(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    cancellation: &CancellationToken,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    load_tool_output_snapshot_with_limit(
        codex_home,
        thread_id,
        artifact_id,
        Some(SnapshotReadLimit {
            max_bytes: usize::MAX,
            cancellation: cancellation.clone(),
            cancelled_message: RECOVERY_SELECTION_CANCELLED,
            oversized_message: "recovery source exceeds addressable memory",
        }),
    )
    .await
}

async fn load_tool_output_snapshot_with_limit(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    read_limit: Option<SnapshotReadLimit>,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    if let Some(limit) = &read_limit {
        limit.check_cancelled()?;
    }
    let id = artifact_id
        .parse::<ToolOutputArtifactId>()
        .map_err(|_| ReadToolOutputError::InvalidArtifactId)?;
    if id.to_string() != artifact_id {
        return Err(ReadToolOutputError::InvalidArtifactId);
    }
    let path = codex_home
        .join("tool-output")
        .join(thread_id)
        .join(format!("{id}.log"));
    tokio::task::spawn_blocking(move || {
        let read_limit = read_limit.as_ref();
        if let Some(limit) = read_limit {
            limit.check_cancelled()?;
        }
        // Capabilities are published before a possibly stalled writer creates
        // its metadata file. Consult custody before interpreting a missing file
        // as expiry; no disk or cache lock is held under this registry guard.
        let failure = observe_canonical_retention(&path)?;
        #[cfg(windows)]
        let snapshot = immutable_snapshot_cache::shared().load_with_metadata(&path, id, |metadata| {
            load_tool_output_snapshot_with_observation(&path, id, metadata, read_limit)
        });
        #[cfg(not(windows))]
        let snapshot = load_tool_output_snapshot_with_observation(&path, id, None, read_limit);
        let snapshot = read_with_canonical_retention_failure(snapshot, failure,
            |snapshot| snapshot.metadata.version == LOGICAL_ARTIFACT_METADATA_VERSION,
        )?;

        if let Some(limit) = read_limit {
            // A Windows lease hit skips the cold loader entirely.
            limit.check_cancelled()?;
            limit.check_size(snapshot.bytes.len() as u64)?;
        }
        Ok(snapshot)
    })
    .await
    .map_err(|err| ReadToolOutputError::Io(format!("failed to read artifact: {err}")))?
}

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
        "access": "unavailable",
        "content_delivered_by_check": false,
        "content_examined_by_check": false,
        "retention": {"observed": "unknown", "guarantee": "point_in_time_only", "indefinite": false},
        "recovery": {"tool": "read_tool_output", "arguments": {"artifact_id": artifact_id, "audit_only": true}},
    });
    match observation {
        Ok(output) => {
            audit["access"] = "readable".into();
            audit["owner_thread_id"] = thread_id.into();
            audit["identity"] = serde_json::json!({
                "canonical_sha256": output["canonical_sha256"],
                "canonical_bytes": output["canonical_bytes"],
                "historical_authenticity": output["historical_authenticity"],
            });
            audit["retention"]["observed"] = "retained".into();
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
            audit["message"] = "Readable now in this thread; check delivered no source bytes. Retained bytes and capture completeness are separate from selection delivery or semantic examination. This grants no future retention, cross-thread access or current-source freshness.".into();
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
                        "instruction": "Recover the exact canonical artifact UUID from the original owner receipt; do not retry the malformed handle or replay its producer.",
                    });
                    ("invalid", "invalid_artifact_id")
                }
                ReadToolOutputError::StillWriting => {
                    audit["recovery"] = serde_json::json!({
                        "instruction": "Resume the live operation with its original owner-issued handle; wait for retention to finish. Do not poll this artifact or replay its producer.",
                    });
                    ("writing", "retention_pending")
                }
                ReadToolOutputError::OwnedByOtherThread { owner_thread_id, .. } => {
                    audit["owner_thread_id"] = owner_thread_id.clone().into();
                    audit["recovery"] = serde_json::json!({
                        "owner_thread_id": owner_thread_id,
                        "instruction": "Have the owning thread recover and share the required evidence using its original selectors. Do not retry this handle in the calling thread or replay its producer.",
                    });
                    ("other_thread", "different_owner")
                }
                ReadToolOutputError::Expired => {
                    audit["recovery"]["instruction"] = "Use output already delivered or inspect affected state. Preserve the handle and original selectors; absence here does not prove global expiry or authorize producer replay.".into();
                    ("unavailable", "not_found_in_calling_thread")
                }
                _ => {
                    audit["recovery"]["instruction"] = "Preserve the handle and original selectors; resolve the reported storage or access failure before recovery. Use already delivered output; do not replay producer effects.".into();
                    ("unavailable", "storage_error")
                }
            };
            audit["access"] = access.into();
            audit["reason"] = reason.into();
            audit["message"] = error.for_model().into();
        }
    }
    (audit, command_log)
}

fn load_tool_output_snapshot_with_observation(
    path: &Path,
    id: ToolOutputArtifactId,
    protected_metadata: Option<LogicalArtifactMetadata>,
    read_limit: Option<&SnapshotReadLimit>,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    let (metadata, snapshot, _family_lease) =
        load_logical_metadata_with_observation(path, id, protected_metadata, read_limit)?;
    let bytes = match snapshot {
        Some(bytes) => bytes,
        None => load_validated_logical_snapshot_with_limit(path, &metadata, read_limit)?,
    };
    if let Some(limit) = read_limit {
        limit.check_cancelled()?;
    }
    Ok(Arc::new(ToolOutputSnapshot {
        metadata,
        bytes,
        indexed_metadata: OnceLock::new(),
        json_syntax: selective_json::SnapshotJsonSyntax::default(),
        structured_rows: structured::SnapshotRows::default(),
        selections: ExactResultCache::new(4, 1024 * 1024),
    }))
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
    let id = artifact_id.parse::<ToolOutputArtifactId>().ok()?;
    if id.to_string() != artifact_id {
        return None;
    }
    let roots = [codex_home.join("tool-output"), codex_home.join("command-output")];
    let thread_id = thread_id.to_string();
    let file_name = format!("{id}.log");
    run_blocking_artifact_io(move || {
        for root in roots {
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

/// Select from bytes already owned by a producer. Disk recovery uses this same
/// selector implementation after validating its persisted snapshot.
fn select_tool_output_snapshot(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
) -> Result<ReadToolOutputResult, ReadToolOutputError> {
    let pointers = selectors
        .iter()
        .any(|selector| matches!(selector, ToolOutputSelector::JsonPointer { .. }))
        .then(|| ValidatedJsonPointers::for_selectors(metadata, snapshot, &selectors));
    select_tool_output_snapshot_indexed(
        (metadata, snapshot),
        selectors,
        token_ceiling,
        pointers.as_ref(),
        usize::MAX,
        None,
        None,
    )
}

/// Source bytes a successful selection charges against a recovery's
/// max_bytes, in the recovery owner's per-result terms: exact payload extents,
/// delivered search context, or a structured page's projected JSON.
fn recovery_source_charge(result: &ToolOutputSelectorResult) -> u64 {
    if result.status != ToolOutputSelectorStatus::Ok {
        return 0;
    }
    if matches!(result.selector, ToolOutputSelector::Structured { .. }) {
        return result
            .value
            .as_ref()
            .and_then(|value| serde_json::to_vec(value).ok())
            .map_or(0, |value| value.len() as u64);
    }
    if result.selector.is_search() {
        return result
            .value
            .as_ref()
            .and_then(|value| value["hydrated_ranges"].as_array())
            .into_iter()
            .flatten()
            .filter(|range| range["text"].is_string() || range["data_base64"].is_string())
            .filter_map(|range| {
                range["canonical_range"]["end"]
                    .as_u64()?
                    .checked_sub(range["canonical_range"]["start"].as_u64()?)
            })
            .sum();
    }
    result
        .canonical_range
        .filter(|_| result.text.is_some() || result.data_base64.is_some() || result.value.is_some())
        .map_or(0, CanonicalByteRange::len)
}

fn materialize_deferred_sections(
    metadata: &LogicalArtifactMetadata,
    snapshot: &[u8],
    selectors: &[ToolOutputSelector],
) -> Option<LogicalArtifactMetadata> {
    let needs_missing_section = selectors.iter().any(|selector| match selector {
        ToolOutputSelector::Section { id } if id != "_code_index"
            && id != source::structure::DEFERRED_STRUCTURE =>
                !metadata.sections.iter().any(|section| section.id == *id),
        _ => false,
    });
    let needs_item_index = selectors.iter().any(|selector|
        matches!(selector, ToolOutputSelector::Search { enclosing: true, .. }))
        && !metadata.sections.iter().any(|section| section.id == "_code_index");
    if !(needs_missing_section || needs_item_index) || !metadata.capture_complete
        || !metadata.complete || !metadata.unavailable_ranges.is_empty()
        || metadata.canonical_bytes != snapshot.len() as u64
    {
        return None;
    }
    let deferred = metadata.sections.iter()
        .find(|section| section.id == source::structure::DEFERRED_STRUCTURE)?
        .value.as_ref()?;
    let markdown = deferred["markdown"].as_bool()?;
    if markdown && !needs_missing_section {
        return None;
    }
    let outline = selectors.iter().any(|selector| matches!(
        selector, ToolOutputSelector::Section { id } if source::structure::is_outline(id)
    ));
    let sections = source::structure::deferred_sections(
        deferred["path"].as_str()?, markdown, snapshot, &metadata.canonical_sha256, outline,
    )?;
    let mut enriched = metadata.clone();
    enriched.sections = sections;
    Some(enriched)
}

fn select_tool_output_snapshot_indexed(
    (metadata, snapshot): (&LogicalArtifactMetadata, &[u8]),
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
    pointers: Option<&ValidatedJsonPointers>,
    source_bytes: usize,
    structured_cache: Option<&structured::SnapshotRows>,
    cancellation: Option<&CancellationToken>,
) -> Result<ReadToolOutputResult, ReadToolOutputError> {
    check_selection_cancelled(cancellation)?;
    let metadata = pointers.map_or(metadata, |pointers| &pointers.metadata);
    let metadata_with_structure = materialize_deferred_sections(metadata, snapshot, &selectors);
    let metadata = metadata_with_structure.as_ref().unwrap_or(metadata);
    check_selection_cancelled(cancellation)?;
    // Normalization decides merges against the same fragment ceiling selection
    // enforces, so it needs the bytes those merges would have to return.
    let selectors = normalize_tool_output_selectors(
        selectors,
        metadata,
        snapshot,
        token_ceiling.min(RECOVERY_FRAGMENT_TOKEN_CEILING),
        token_ceiling,
    );
    let mut response = ReadToolOutputResult {
        artifact_id: metadata.artifact_id.clone(),
        canonical_sha256: metadata.canonical_sha256.clone(),
        canonical_bytes: metadata.canonical_bytes,
        retained_bytes: metadata.retained_bytes,
        capture_complete: metadata.version != 0 && metadata.capture_complete,
        complete: false,
        unavailable_ranges: metadata.unavailable_ranges.clone(),
        results: Vec::with_capacity(selectors.len()),
    };
    let mut cost = SelectorResponseCost::new(metadata, &[]);
    let retry_ceiling = token_ceiling.saturating_add(RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN);
    for (index, selector) in selectors.iter().enumerate() {
        check_selection_cancelled(cancellation)?;
        // Search and structured pages are not indivisible exact values. Share
        // the remaining response capacity so the first cannot starve later ones.
        let selection_ceiling = if selector.is_paged() {
            let occupied = cost.size(response.complete).tokens();
            // A page measures the entire response, including its existing envelope.
            occupied
                .saturating_add(token_ceiling.saturating_sub(occupied) / (selectors.len() - index))
                .min(token_ceiling)
        } else {
            token_ceiling
        };
        // Mirror the recovery owner's in-order source-byte charges so a later
        // structured page is shortened to what earlier selections leave.
        let structured_source_bytes = if source_bytes != usize::MAX
            && (selector.is_paged() || matches!(selector, ToolOutputSelector::Tail { .. }))
        {
            let remaining =
                response
                    .results
                    .iter()
                    .fold(source_bytes as u64, |remaining, result| {
                        let charge = recovery_source_charge(result);
                        if charge <= remaining {
                            remaining - charge
                        } else {
                            remaining
                        }
                    });
            usize::try_from(remaining).unwrap_or(usize::MAX)
        } else {
            source_bytes
        };
        // A lone script byte range has no siblings to starve. Size its first
        // UTF-8-aligned child against the actual escaped payload budget, leaving
        // one display fragment for the overflow descriptor and continuation.
        // Display-sized children can exhaust the drain's page limit long before
        // filling the script payload (each suffix also costs a subdivision).
        let fragment_ceiling = if selectors.len() == 1
            && matches!(selector, ToolOutputSelector::Bytes { .. })
            && selection_ceiling > RECOVERY_AGGREGATE_TOKEN_CEILING
            && source_bytes != usize::MAX
            && source_bytes >= codex_utils_string::approx_bytes_for_tokens(selection_ceiling)
        {
            selection_ceiling - RECOVERY_FRAGMENT_TOKEN_CEILING
        } else {
            selection_ceiling.min(RECOVERY_FRAGMENT_TOKEN_CEILING)
        };
        let mut selected =
            if let Some(message) = pointers.and_then(|pointers| pointers.error(selector)) {
                let mut result = ToolOutputSelectorResult::state(
                    selector.clone(),
                    ToolOutputSelectorStatus::Invalid,
                );
                result.message = Some(message.into());
                result.child_selectors = vec![ToolOutputSelector::Bytes {
                    start: 0,
                    end: metadata.retained_bytes,
                }];
                result
            } else {
                select_logical_artifact(
                    metadata,
                    snapshot,
                    selector.clone(),
                    fragment_ceiling,
                    selection_ceiling,
                    &response.results,
                    Some(&cost),
                    structured_source_bytes,
                    structured_cache,
                    cancellation,
                )
            };
        check_selection_cancelled(cancellation)?;
        if selected.status == ToolOutputSelectorStatus::SelectorTooLarge
            && let Some(completed) =
                internally_drain_exact_subdivisions(metadata, snapshot, &selected, retry_ceiling)
        {
            let completed_cost = selector_serialized_cost(&completed);
            let complete = (response.results.is_empty() || response.complete)
                && completed.status == ToolOutputSelectorStatus::Ok
                && completed.complete;
            if cost.with_next(completed_cost, complete).tokens() <= retry_ceiling
                || SelectorResponseCost::new(metadata, &[])
                    .with_next(completed_cost, true)
                    .tokens()
                    <= retry_ceiling
            {
                selected = completed;
            }
        }
        response.complete = (response.results.is_empty() || response.complete)
            && selected.status == ToolOutputSelectorStatus::Ok
            && selected.complete;
        cost.push(selector_serialized_cost(&selected));
        response.results.push(selected);
        if cost.size(response.complete).tokens() <= retry_ceiling {
            continue;
        }
        let Some(selected) = response.results.last_mut() else {
            unreachable!("the selected result was just appended");
        };
        if selected.status == ToolOutputSelectorStatus::Ok {
            let previous = &*selected;
            let mut omitted = previous
                .canonical_range
                .map(|range| {
                    too_large_result(
                        previous.selector.clone(),
                        range,
                        previous.child_selectors.clone(),
                        metadata,
                        snapshot,
                        token_ceiling.min(RECOVERY_FRAGMENT_TOKEN_CEILING),
                    )
                })
                .unwrap_or_else(|| {
                    let mut omitted = ToolOutputSelectorResult::state(
                        previous.selector.clone(),
                        ToolOutputSelectorStatus::AggregateOmitted,
                    );
                    omitted.child_selectors = previous.child_selectors.clone();
                    omitted
                });
            omitted.status = ToolOutputSelectorStatus::AggregateOmitted;
            omitted.exact_bytes = previous.exact_bytes;
            omitted.canonical_range = previous.canonical_range;
            // This page was omitted, so its next-page cursor is not deliverable.
            omitted.continuation = Some(previous.selector.clone());
            omitted.message = Some(
                "exact value cannot fit this final transaction; retry only with the advertised continuation or deterministic child selectors"
                    .to_string(),
            );
            *selected = omitted;
            cost.replace(cost.parts.len() - 1, selector_serialized_cost(selected));
        }
        response.complete = false;
        // A later selector can exhaust the envelope after an earlier value has
        // fitted. Keep the batch addressable instead of discarding every result
        // and forcing a model/tool retry with fewer selectors. Compact from the
        // tail so retained search hydration never references an omitted prefix.
        if cost.size(false).tokens() > token_ceiling {
            for index in (0..response.results.len()).rev() {
                let previous = &response.results[index];
                if !matches!(
                    previous.status,
                    ToolOutputSelectorStatus::Ok
                        | ToolOutputSelectorStatus::SelectorTooLarge
                        | ToolOutputSelectorStatus::AggregateOmitted
                ) {
                    continue;
                }
                let mut omitted = ToolOutputSelectorResult::state(
                    previous.selector.clone(),
                    ToolOutputSelectorStatus::AggregateOmitted,
                );
                omitted.exact_bytes = previous.exact_bytes;
                omitted.canonical_range = previous.canonical_range;
                omitted.continuation = Some(previous.selector.clone());
                response.results[index] = omitted;
                cost.replace(index, selector_serialized_cost(&response.results[index]));
                if cost.size(false).tokens() <= token_ceiling {
                    break;
                }
            }
        }
        if cost.size(false).tokens() > token_ceiling {
            return Err(ReadToolOutputError::InvalidRange(
                "normalized selector manifest cannot fit a bounded typed-overflow response; use fewer selectors"
                    .to_string(),
            ));
        }
    }
    response.complete = response
        .results
        .iter()
        .all(|result| result.status == ToolOutputSelectorStatus::Ok && result.complete);
    if !response_fits_recovery_retry_avoidance_ceiling(&response, token_ceiling) {
        return Err(ReadToolOutputError::InvalidRange(
            "selector response exceeds its final recovery ceiling".to_string(),
        ));
    }
    Ok(response)
}

type FileLineIndexKey = ExactReuseKey<(), (String, u64), &'static str, ()>;

static FILE_LINE_INDEXES: OnceLock<ExactResultCache<FileLineIndexKey, Vec<u64>>> =
    OnceLock::new();

fn producer_line_starts(canonical: &CanonicalToolResult) -> Vec<u64> {
    // Reuse LF coordinates across different queries on these same bytes. An
    // absent index for newline-dense input is not a cached success.
    if canonical.kind != CanonicalToolResultKind::Text
        || !canonical.complete
        || canonical.bytes.len() < 16 * 1024
    {
        return canonical_line_starts(&canonical.bytes).unwrap_or_default();
    }
    let key = ExactReuseKey {
        operation: "source.line_starts",
        inputs: (),
        source_revision: (canonical.sha256.clone(), canonical.exact_bytes),
        backend: "canonical_utf8",
        configuration: (),
    };
    let cache = FILE_LINE_INDEXES.get_or_init(|| ExactResultCache::new(32, 1024 * 1024));
    if let Some(starts) = cache.get(&key) {
        return (*starts).clone();
    }
    let Ok(starts) = canonical_line_starts(&canonical.bytes) else {
        return Vec::new();
    };
    let charge = starts.capacity() * std::mem::size_of::<u64>() + 256;
    if charge <= 128 * 1024 {
        cache.insert(key, Arc::new(starts.clone()), charge);
    }
    starts
}

fn producer_snapshot_metadata(
    canonical: &CanonicalToolResult,
    artifact_id: String,
) -> LogicalArtifactMetadata {
    LogicalArtifactMetadata {
        version: LOGICAL_ARTIFACT_METADATA_VERSION,
        artifact_id,
        canonical_kind: canonical.kind,
        canonical_sha256: canonical.sha256.clone(),
        retained_sha256: None,
        canonical_bytes: canonical.exact_bytes,
        retained_bytes: canonical.exact_bytes,
        capture_complete: canonical.complete,
        complete: canonical.unavailable_ranges.is_empty(),
        unavailable_ranges: canonical.unavailable_ranges.clone(),
        json_pointers: canonical.json_pointers.clone(),
        sections: canonical.sections.clone(),
        // A newline-dense result keeps byte, pointer and section selection;
        // only its line and search selectors fail, explicitly.
        line_starts: producer_line_starts(canonical),
        segments: Vec::new(),
    }
}

/// Select exact excerpts from the canonical bytes the producer still owns.
/// The caller must have persisted this same identity before exposing its handle.
pub fn select_producer_snapshot(
    canonical: &CanonicalToolResult,
    artifact_id: &str,
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
) -> Result<ReadToolOutputResult, ReadToolOutputError> {
    select_tool_output_snapshot(
        &producer_snapshot_metadata(canonical, artifact_id.to_owned()),
        &canonical.bytes,
        selectors,
        token_ceiling,
    )
}


#[derive(Clone, Copy, PartialEq, Eq)]
enum FileSelectionBudget {
    Script,
    Model(usize),
}

type FileSelectionKey =
    ExactReuseKey<Option<Vec<ToolOutputSelector>>, (String, u64), &'static str, FileSelectionBudget>;

type PreparedFileSelection = (ReadToolOutputResult, Option<ToolOutputSelector>);

static FILE_SELECTIONS: OnceLock<ExactResultCache<FileSelectionKey, PreparedFileSelection>> =
    OnceLock::new();

/// Native read_file already opened and hashed the current authorized bytes.
/// Only byte-derived preparation is reused; the caller remains responsible for
/// paths, receipts, inspection, recovery artifacts and the current delivery.
pub fn select_current_file_snapshot(
    canonical: &CanonicalToolResult,
    selectors: Option<Vec<ToolOutputSelector>>,
    script: bool,
    token_ceiling: usize,
) -> Result<(ReadToolOutputResult, Option<ToolOutputSelector>), ReadToolOutputError> {
    let budget = if script {
        FileSelectionBudget::Script
    } else {
        FileSelectionBudget::Model(
            token_ceiling.min(RECOVERY_AGGREGATE_TOKEN_CEILING.saturating_sub(1_000)),
        )
    };
    // Cache only queries resolved from the current canonical bytes. JSON
    // pointers here are lexical addresses validated by the selector owner.
    // Structural indexes and other dependencies are not covered by this key.
    let key = (canonical.kind == CanonicalToolResultKind::Text
        && canonical.complete
        && canonical.unavailable_ranges.is_empty()
        && canonical.sections.is_empty()
        && canonical.bytes.len() >= 1024
        && selectors.as_ref().is_none_or(|selectors| {
            selectors.iter().all(|selector| matches!(selector,
                ToolOutputSelector::Lines { .. }
                | ToolOutputSelector::Bytes { .. }
                | ToolOutputSelector::Tail { .. }
                | ToolOutputSelector::JsonPointer { .. }
                | ToolOutputSelector::Search { regex: false, enclosing: false, .. }))
        }))
        .then(|| ExactReuseKey {
            operation: "read_file.selection",
            inputs: selectors.clone(),
            source_revision: (canonical.sha256.clone(), canonical.exact_bytes),
            backend: "current_file_text",
            configuration: budget,
        });
    let cache = FILE_SELECTIONS.get_or_init(|| ExactResultCache::new(32, 2 * 1024 * 1024));
    if let Some(result) = key.as_ref().and_then(|key| cache.get(key)) {
        return Ok((*result).clone());
    }
    let (result, continuation) = match budget {
        FileSelectionBudget::Script => select_file_snapshot_for_script(canonical, selectors)?,
        FileSelectionBudget::Model(tokens) => {
            select_file_snapshot_with_ceiling(canonical, selectors, tokens)?
        }
    };
    // A normal default preview can have an exact continuation. It carries
    // no artifact ID; the caller binds recovery to this new observation.
    // Never cache an incomplete explicit selection or search cursor.
    if let Some(key) = key
        && (continuation.is_none()
            || (key.inputs.is_none()
                && matches!(continuation, Some(ToolOutputSelector::Bytes { .. }))))
        && result.selection_status() == "complete"
        && result.results.iter().all(|row| {
            !row.selector.is_search()
                || row.value.as_ref().is_some_and(|value| {
                    value["coverage_complete"] == true && value["search_exhausted"] == true
                })
        })
        && let Ok(encoded) = serde_json::to_vec(&result)
        && let Ok(inputs) = serde_json::to_vec(&key.inputs)
        && encoded.len().saturating_add(inputs.len()) <= 256 * 1024
    {
        let charge = encoded.len() + inputs.len() + 1024;
        cache.insert(key, Arc::new((result.clone(), continuation.clone())), charge);
    }
    Ok((result, continuation))
}

/// Script consumers get exact data independently of the cell's display budget.
/// Bound the serialized payload, including escaping, rather than its token estimate.
pub fn select_file_snapshot_for_script(
    canonical: &CanonicalToolResult,
    selectors: Option<Vec<ToolOutputSelector>>,
) -> Result<(ReadToolOutputResult, Option<ToolOutputSelector>), ReadToolOutputError> {
    const MAX_SCRIPT_BYTES: usize = 1024 * 1024;
    let metadata = producer_snapshot_metadata(canonical, uuid::Uuid::nil().to_string());
    let default_read = selectors.is_none();
    let selectors = selectors.unwrap_or_else(|| {
        let mut end = canonical.exact_bytes.min(MAX_SCRIPT_BYTES as u64) as usize;
        if let Err(error) = std::str::from_utf8(&canonical.bytes[..end])
            && error.error_len().is_none()
        {
            // A default text page must not split its last Unicode scalar.
            // Genuine binary data keeps the exact byte/base64 contract.
            end = error.valid_up_to();
        }
        vec![ToolOutputSelector::Bytes {
            start: 0,
            end: end as u64,
        }]
    });
    // Scripts get the same semantic-address validation as direct and recovered
    // selections: malformed, incomplete or ambiguous JSON never presents a
    // decoded value.
    let pointers = selectors
        .iter()
        .any(|selector| matches!(selector, ToolOutputSelector::JsonPointer { .. }))
        .then(|| ValidatedJsonPointers::for_selectors(&metadata, &canonical.bytes, &selectors));
    let metadata = pointers
        .as_ref()
        .map_or(metadata, |pointers| pointers.metadata.clone());
    let mut response = ReadToolOutputResult {
        artifact_id: metadata.artifact_id.clone(),
        canonical_sha256: canonical.sha256.clone(),
        canonical_bytes: canonical.exact_bytes,
        retained_bytes: canonical.exact_bytes,
        capture_complete: canonical.complete,
        complete: true,
        unavailable_ranges: canonical.unavailable_ranges.clone(),
        results: Vec::new(),
    };
    let mut continuation = None;
    // The envelope and previously selected fragments do not change while
    // admitting the next selector. Size each fragment once instead of
    // serializing the growing prefix (up to 64 times).
    let mut cost = SelectorResponseCost::new(&metadata, &[]);
    let envelope_bytes = serde_json::to_vec(&response)
        .map(|bytes| bytes.len())
        .unwrap_or(MAX_SCRIPT_BYTES);
    let selectors = normalize_tool_output_selectors_with_fit(selectors, &metadata, |selector| {
        exact_script_fragment_price(
            &metadata, &canonical.bytes, selector,
            (MAX_SCRIPT_BYTES - 128 * 1024).saturating_sub(envelope_bytes),
        ).is_some_and(|(_, fits)| fits)
    });
    let mut result_bytes = 0usize;
    for selector in selectors {
        let remaining = (MAX_SCRIPT_BYTES - 128 * 1024)
            .saturating_sub(envelope_bytes)
            .saturating_sub(result_bytes)
            .saturating_sub(usize::from(!response.results.is_empty()));
        let mut semantic_overflow = false;
        let mut selected = if let Some(message) = pointers
            .as_ref()
            .and_then(|pointers| pointers.error(&selector))
        {
            let mut result = ToolOutputSelectorResult::state(
                selector.clone(),
                ToolOutputSelectorStatus::Invalid,
            );
            result.message = Some(message.into());
            result.child_selectors = vec![ToolOutputSelector::Bytes {
                start: 0,
                end: metadata.retained_bytes,
            }];
            result
        } else if matches!(selector, ToolOutputSelector::Tail { .. }) {
            snapshot_tail_result(&selector, &canonical.bytes, remaining)
        } else if matches!(selector, ToolOutputSelector::Structured { .. }) {
            let coverage_complete = metadata.capture_complete
                && metadata.complete
                && metadata.unavailable_ranges.is_empty();
            structured::select_snapshot(&canonical.bytes, &metadata.line_starts, None, selector.clone(), coverage_complete, None,
                |frame| serde_json::to_vec(frame).map_or(0, |bytes| remaining.saturating_sub(bytes.len())))
        } else if selector.is_search() {
            search_logical_artifact(
                (&metadata, &canonical.bytes),
                selector.clone(),
                SearchBudget::SelectorBytes(remaining),
                usize::MAX,
                &response.results,
                Some(&cost),
                None,
            )
        } else if let Some(range) = oversized_json_selection(
            &metadata, &canonical.bytes, &selector, remaining, None,
        ).or_else(|| {
            exact_script_fragment_price(&metadata, &canonical.bytes, &selector, remaining)
                .filter(|(_, fits)| !fits)
                .map(|(range, _)| range)
        }) {
            semantic_overflow = true;
            let mut result = ToolOutputSelectorResult::state(
                selector.clone(), ToolOutputSelectorStatus::SelectorTooLarge,
            );
            result.exact_bytes = Some(range.len());
            result.canonical_range = Some(range);
            result
        } else {
            exact_selector_result(&metadata, &canonical.bytes, selector.clone())
        };
        loop {
            // Reserve enough room for all remaining selectors' overflow metadata.
            let serialized = serde_json::to_string(&selected)
                .map_err(|error| ReadToolOutputError::InvalidRange(error.to_string()))?;
            let selected_cost = SelectorPartCost {
                serialized: TokenCountEstimate::new(&serialized),
                successful: selected.status == ToolOutputSelectorStatus::Ok,
                complete: selected.complete,
            };
            let next_bytes = result_bytes
                .saturating_add(serialized.len())
                .saturating_add(usize::from(!response.results.is_empty()));
            let fits = envelope_bytes.saturating_add(next_bytes) <= MAX_SCRIPT_BYTES - 128 * 1024;
            if fits && !semantic_overflow {
                result_bytes = next_bytes;
                cost.push(selected_cost);
                response.results.push(selected);
                break;
            }
            if default_read
                && let Some(range) = selected.canonical_range
                && range.end > 1
            {
                if let Ok(text) = std::str::from_utf8(&canonical.bytes[..range.end as usize]) {
                    // Prefix serialization is monotonic only on this UTF-8
                    // byte-selector branch, not on merged search hydration.
                    let mut low = 0;
                    let mut high = text.len();
                    let mut best = successful_byte_selector_result(CanonicalByteRange::new(0, 0), &[]);
                    while low < high {
                        let mut end = low + (high - low).div_ceil(2);
                        while end > low && !text.is_char_boundary(end) { end -= 1; }
                        if end == low {
                            end += text[low..].chars().next().map_or(0, char::len_utf8);
                        }
                        let candidate = successful_byte_selector_result(CanonicalByteRange::new(0, end as u64), &canonical.bytes[..end]);
                        let fits = serde_json::to_vec(&candidate).map_err(|error| ReadToolOutputError::InvalidRange(error.to_string()))?.len() <= remaining;
                        if fits { low = end; best = candidate; } else {
                            high = end.saturating_sub(1);
                            while high > low && !text.is_char_boundary(high) { high -= 1; }
                        }
                    }
                    selected = best;
                    semantic_overflow = false;
                    // The common admission path below still checks the hard cap.
                    continue;
                }
                // Binary prefixes are exact base64 selections; requiring UTF-8
                // here can shrink a leading invalid byte to an empty page.
                let end = range.end as usize / 2;
                selected = successful_byte_selector_result(
                    CanonicalByteRange::new(0, end as u64),
                    &canonical.bytes[..end],
                );
                semantic_overflow = false;
                continue;
            }
            let mut omitted = selected
                .canonical_range
                .map(|range| {
                    too_large_result(
                        selector.clone(),
                        range,
                        Vec::new(),
                        &metadata,
                        &canonical.bytes,
                        RECOVERY_AGGREGATE_TOKEN_CEILING,
                    )
                })
                .unwrap_or_else(|| {
                    ToolOutputSelectorResult::state(
                        selector.clone(),
                        ToolOutputSelectorStatus::AggregateOmitted,
                    )
                });
            omitted.status = ToolOutputSelectorStatus::AggregateOmitted;
            omitted.exact_bytes = selected.exact_bytes;
            omitted.canonical_range = selected.canonical_range;
            // The bounded prefix alone is not a complete recovery recipe when
            // the range is too large for an automatic subdivision plan.
            if let (Some(range), Some(ToolOutputSelector::Bytes { end, .. })) =
                (selected.canonical_range, omitted.child_selectors.first())
                && *end < range.end
            {
                omitted.child_selectors.push(ToolOutputSelector::Bytes {
                    start: *end,
                    end: range.end,
                });
            }
            omitted.message = Some("Selection exceeds the 1 MiB script payload cap; recover the exact range through continuation or child_selectors, not the original selector.".into());
            let serialized = serde_json::to_string(&omitted)
                .map_err(|error| ReadToolOutputError::InvalidRange(error.to_string()))?;
            result_bytes = result_bytes
                .saturating_add(serialized.len())
                .saturating_add(usize::from(!response.results.is_empty()));
            cost.push(SelectorPartCost {
                serialized: TokenCountEstimate::new(&serialized),
                successful: omitted.status == ToolOutputSelectorStatus::Ok,
                complete: omitted.complete,
            });
            response.results.push(omitted);
            break;
        }
    }
    response.complete = response
        .results
        .iter()
        .all(|result| result.status == ToolOutputSelectorStatus::Ok && result.complete);
    if default_read
        && let Some(end) = response
            .results
            .first()
            .and_then(|result| result.canonical_range.map(|range| range.end))
        && end < canonical.exact_bytes
    {
        continuation = Some(ToolOutputSelector::Bytes {
            start: end,
            end: canonical.exact_bytes,
        });
    }
    if !serde_json::to_vec(&response).is_ok_and(|bytes| bytes.len() <= MAX_SCRIPT_BYTES) {
        return Err(ReadToolOutputError::InvalidRange(
            "selector response exceeds the 1 MiB script payload cap; use fewer selectors".into(),
        ));
    }
    Ok((response, continuation))
}

pub fn select_file_snapshot_with_ceiling(
    canonical: &CanonicalToolResult,
    selectors: Option<Vec<ToolOutputSelector>>,
    token_ceiling: usize,
) -> Result<(ReadToolOutputResult, Option<ToolOutputSelector>), ReadToolOutputError> {
    let token_ceiling = token_ceiling.min(RECOVERY_AGGREGATE_TOKEN_CEILING.saturating_sub(1_000));
    let artifact_id = uuid::Uuid::nil().to_string();
    if let Some(selectors) = selectors {
        let metadata = producer_snapshot_metadata(canonical, artifact_id);
        return select_tool_output_snapshot(&metadata, &canonical.bytes, selectors, token_ceiling)
            .map(|result| (result, None));
    }
    // Leave room for the file-specific path, coverage, and continuation fields,
    // and the enclosing code-mode result, outside the shared recovery envelope.
    let page_bytes = largest_fitting_byte_prefix(
        &artifact_id,
        canonical.exact_bytes,
        CanonicalByteRange::new(0, canonical.exact_bytes),
        &canonical.bytes,
        token_ceiling,
    );
    let budget_error = || ReadToolOutputError::InvalidRange(
        "response budget is too small for the first source fragment".into(),
    );
    if page_bytes == 0 && canonical.exact_bytes != 0 {
        return Err(budget_error());
    }
    let range = CanonicalByteRange::new(0, page_bytes);
    let continuation = (page_bytes < canonical.exact_bytes).then_some(ToolOutputSelector::Bytes {
        start: page_bytes,
        end: canonical.exact_bytes,
    });
    let response = ReadToolOutputResult {
        artifact_id,
        canonical_sha256: canonical.sha256.clone(),
        canonical_bytes: canonical.exact_bytes,
        retained_bytes: canonical.exact_bytes,
        capture_complete: true,
        complete: true,
        unavailable_ranges: Vec::new(),
        results: vec![successful_byte_selector_result(
            range,
            &canonical.bytes[..page_bytes as usize],
        )],
    };
    if !response_fits_recovery_token_ceiling(&response, token_ceiling) {
        return Err(budget_error());
    }
    Ok((response, continuation))
}

/// Advertise a bounded window of independently readable pages. The original
/// continuation still describes the entire remaining extent.
pub fn bounded_page_selectors(
    artifact_id: &str,
    bytes: &[u8],
    mut start: u64,
    end: u64,
    token_ceiling: usize,
) -> Vec<ToolOutputSelector> {
    let mut pages = Vec::new();
    let end = end.min(bytes.len() as u64);
    // A validated UTF-8 tail can be sliced at later page boundaries without
    // rescanning the overlapping suffix. Invalid/binary tails keep the exact
    // per-range validation path, including readable suffixes after bad bytes.
    let text = bytes.get(start as usize..end as usize)
        .and_then(|tail| std::str::from_utf8(tail).ok());
    let text_start = start;
    while start < end && pages.len() < 8 {
        let range_text = text.and_then(|text| text.get((start - text_start) as usize..))
            .or_else(|| bytes.get(start as usize..end as usize)
                .and_then(|tail| std::str::from_utf8(tail).ok()));
        let length = largest_fitting_byte_prefix_with_text(
            artifact_id,
            bytes.len() as u64,
            CanonicalByteRange::new(start, end),
            bytes,
            token_ceiling,
            range_text,
        );
        if length == 0 {
            break;
        }
        pages.push(ToolOutputSelector::Bytes {
            start,
            end: start + length,
        });
        start += length;
    }
    pages
}




fn open_regular_artifact(path: &Path) -> Result<(File, u64), ReadToolOutputError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    configure_no_follow_open(&mut options);
    let file = options.open(path).map_err(map_artifact_open_error)?;
    let metadata = file
        .metadata()
        .map_err(|err| ReadToolOutputError::Io(format!("failed to inspect artifact: {err}")))?;
    if !metadata.is_file() || metadata_is_reparse_point(&metadata) {
        return Err(ReadToolOutputError::Expired);
    }
    Ok((file, metadata.len()))
}

fn map_artifact_open_error(error: std::io::Error) -> ReadToolOutputError {
    if error.kind() == std::io::ErrorKind::NotFound
        || error.raw_os_error().is_some_and(is_no_follow_error)
    {
        ReadToolOutputError::Expired
    } else {
        ReadToolOutputError::Io(format!("failed to open artifact: {error}"))
    }
}

#[cfg(windows)]
fn configure_no_follow_open(options: &mut std::fs::OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
}

#[cfg(unix)]
fn configure_no_follow_open(options: &mut std::fs::OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;

    options.custom_flags(libc::O_NOFOLLOW);
}

#[cfg(not(any(unix, windows)))]
fn configure_no_follow_open(_options: &mut std::fs::OpenOptions) {}

#[cfg(windows)]
fn is_no_follow_error(_raw_os_error: i32) -> bool {
    false
}

#[cfg(unix)]
fn is_no_follow_error(raw_os_error: i32) -> bool {
    raw_os_error == libc::ELOOP
}

#[cfg(not(any(unix, windows)))]
fn is_no_follow_error(_raw_os_error: i32) -> bool {
    false
}

#[cfg(windows)]
fn metadata_is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn metadata_is_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

fn active_tool_history_protection_path(artifact_path: &Path) -> PathBuf {
    ArtifactProtection::ToolHistory.path(artifact_path)
}

fn sync_parent_directory(path: &Path) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let result = sync_directory(parent);
    match result {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::Unsupported
                    | std::io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn sync_directory(_path: &Path) -> std::io::Result<()> {
    // FlushFileBuffers does not support ordinary read-only directory handles.
    // Previously this always-failing open/flush was masked by the caller. File
    // data is synced at the barrier; Windows directory durability is best effort.
    Ok(())
}

#[cfg(not(windows))]
fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path).and_then(|directory| directory.sync_all())
}

async fn run_blocking_artifact_io<T, F>(operation: F) -> std::io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> std::io::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(std::io::Error::other)?
}

fn artifact_is_protected_blocking(artifact_path: &Path) -> std::io::Result<bool> {
    for protection in [ArtifactProtection::ToolHistory, ArtifactProtection::DurableReceipt] {
        if retention_protection_marker_status(
            &protection.path(artifact_path),
            protection.marker_bytes(),
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}


fn note_completed_protection_reconciliation(root: &Path, installed_mode: RetentionModeKind) {
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        return;
    };
    if installed_mode != RetentionModeKind::Indexed
        && let RetentionRootMode::ScanOnly {
            operations_since_probe,
        } = &mut state.mode
    {
        *operations_since_probe = operations_since_probe.saturating_add(1);
    }
}

fn publish_known_record(token: &RetentionIndexToken, record: ArtifactRetentionRecord) {
    let Some(generation) = token.generation else {
        return;
    };
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(&token.root) else {
        transition_current_root_to_dirty(&mut registry, &token.root);
        return;
    };
    debug_assert_eq!(token.generation, Some(generation));
    let disposition = retention_delta_disposition(token, state);
    if disposition == RetentionDeltaDisposition::RejectStale {
        transition_current_root_to_dirty(&mut registry, &token.root);
        return;
    }
    match disposition {
        RetentionDeltaDisposition::ApplyIndexed => {}
        RetentionDeltaDisposition::IgnoreScanOnly => return,
        RetentionDeltaDisposition::RejectCurrent => {
            transition_current_root_to_dirty(&mut registry, &token.root);
            return;
        }
        RetentionDeltaDisposition::RejectStale => unreachable!("handled above"),
    }
    let invariant_failed = match &mut state.mode {
        RetentionRootMode::Indexed(index) => {
            if index.insert(record) {
                index.note_logical_mutation();
                if index.is_near_limit() && !index.near_limit_reconciled {
                    index.near_limit_pending = true;
                }
                false
            } else {
                true
            }
        }
        RetentionRootMode::Dirty | RetentionRootMode::ScanOnly { .. } => false,
        RetentionRootMode::Reconciling { invalidated } => {
            *invalidated = true;
            false
        }
    };
    if invariant_failed {
        transition_current_root_to_dirty(&mut registry, &token.root);
    }
}

fn publish_known_remove(token: &RetentionIndexToken, path: &Path, eviction: bool) {
    let Some(generation) = token.generation else {
        return;
    };
    let path = normalized_retention_path(path);
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(&token.root) else {
        transition_current_root_to_dirty(&mut registry, &token.root);
        return;
    };
    debug_assert_eq!(token.generation, Some(generation));
    let disposition = retention_delta_disposition(token, state);
    if disposition == RetentionDeltaDisposition::RejectStale {
        transition_current_root_to_dirty(&mut registry, &token.root);
        return;
    }
    match disposition {
        RetentionDeltaDisposition::ApplyIndexed => {}
        RetentionDeltaDisposition::IgnoreScanOnly => return,
        RetentionDeltaDisposition::RejectCurrent => {
            transition_current_root_to_dirty(&mut registry, &token.root);
            return;
        }
        RetentionDeltaDisposition::RejectStale => unreachable!("handled above"),
    }
    match &mut state.mode {
        RetentionRootMode::Indexed(index) => {
            index.remove(&path);
            if !eviction {
                index.note_logical_mutation();
            }
            if !index.is_near_limit() {
                index.near_limit_reconciled = false;
            }
        }
        RetentionRootMode::Dirty | RetentionRootMode::ScanOnly { .. } => {}
        RetentionRootMode::Reconciling { invalidated } => {
            *invalidated = true;
        }
    }
}

/// Rebuilds the root's index from a full scan, and reports the artifacts
/// whose transaction markers the scan listed.
fn reconcile_retention_root_listing_transactions_blocking(
    root: &Path,
    transactions: &mut Vec<PathBuf>,
) -> RetentionModeKind {
    if indexing_disabled().load(Ordering::Acquire) {
        return RetentionModeKind::Disabled;
    }
    let root = normalized_tool_output_root(root);
    let generation = {
        let mut registry = lock_retention_registry();
        if !registry.roots.contains_key(&root)
            && insert_dirty_root(&mut registry, root.clone()).is_none()
        {
            return RetentionModeKind::Disabled;
        }
        let Some(generation) = next_index_generation() else {
            return RetentionModeKind::Disabled;
        };
        registry.access_clock = registry.access_clock.saturating_add(1);
        let access = registry.access_clock;
        let Some(state) = registry.roots.get_mut(&root) else {
            return RetentionModeKind::Disabled;
        };
        state.generation = generation;
        state.mode = RetentionRootMode::Reconciling { invalidated: false };
        state.last_access = access;
        generation
    };

    let scan = scan_retention_root_blocking(&root, MAX_RETENTION_INDEX_RECORDS).map(
        |(candidate, listed)| {
            *transactions = listed;
            candidate
        },
    );
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(&root) else {
        let _ = insert_dirty_root(&mut registry, root);
        return RetentionModeKind::Dirty;
    };
    if state.generation != generation {
        return root_mode_kind(&state.mode);
    }
    let invalidated = matches!(
        state.mode,
        RetentionRootMode::Reconciling { invalidated: true }
    );
    if invalidated {
        if let Some(generation) = next_index_generation() {
            state.generation = generation;
        }
        state.mode = RetentionRootMode::Dirty;
        return RetentionModeKind::Dirty;
    }
    match scan {
        Ok(candidate) => {
            match candidate {
                RetentionScanCandidate::Indexed(index) => {
                    state.mode = RetentionRootMode::Indexed(index);
                    RetentionModeKind::Indexed
                }
                RetentionScanCandidate::Oversized => {
                    state.mode = RetentionRootMode::ScanOnly {
                        operations_since_probe: 0,
                    };
                    RetentionModeKind::ScanOnly
                }
            }
        }
        Err(_) => {
            state.mode = RetentionRootMode::Dirty;
            RetentionModeKind::Dirty
        }
    }
}

fn prepare_retention_mode_blocking(root: &Path, force_reconciliation: bool) -> Option<RetentionModeKind> {
    if indexing_disabled().load(Ordering::Acquire) {
        return Some(RetentionModeKind::Disabled);
    }
    let root = normalized_tool_output_root(root);
    let mode = {
        let mut registry = lock_retention_registry();
        if let Some(state) = registry.roots.get_mut(&root) {
            match &mut state.mode {
                RetentionRootMode::Indexed(index) => {
                    if force_reconciliation || index.near_limit_pending {
                        RetentionModeKind::Dirty
                    } else if index.logical_mutations_since_reconciliation
                        < RETENTION_RECONCILIATION_INTERVAL
                        || index.background_reconciliation_pending
                    {
                        RetentionModeKind::Indexed
                    } else if schedule_background_retention_reconciliation(&root) {
                        index.background_reconciliation_pending = true;
                        RetentionModeKind::Indexed
                    } else {
                        RetentionModeKind::Dirty
                    }
                }
                RetentionRootMode::Dirty | RetentionRootMode::Reconciling { .. } => {
                    RetentionModeKind::Dirty
                }
                RetentionRootMode::ScanOnly {
                    operations_since_probe,
                } => {
                    if force_reconciliation
                        || *operations_since_probe >= RETENTION_RECONCILIATION_INTERVAL - 1
                    {
                        RetentionModeKind::Dirty
                    } else {
                        *operations_since_probe = operations_since_probe.saturating_add(1);
                        RetentionModeKind::ScanOnly
                    }
                }
            }
        } else {
            RetentionModeKind::Dirty
        }
    };
    if mode != RetentionModeKind::Dirty {
        return Some(mode);
    }
    if defer_inline_retention_rebuild(&root) {
        return Some(RetentionModeKind::Indexed);
    }
    // A permit holder rebuilds without the shared lock, then recovers the
    // interrupted transactions the scan listed once the lock is back.
    let rebuild_started = std::time::Instant::now();
    let mut transactions = Vec::new();
    let reconciled = without_shared_retention_lock(&root, || {
        reconcile_retention_root_listing_transactions_blocking(&root, &mut transactions)
    });
    record_slow_artifact_commit_phase(&root, "inline_index_rebuild", rebuild_started);
    let Some(reconciled) = reconciled else {
        // The scan may already have published locally. Retire that view before
        // this permit holder can use it for eviction or admission.
        let mut registry = lock_retention_registry();
        transition_current_root_to_dirty(&mut registry, &root);
        return None;
    };
    if !transactions.is_empty() && retention_shared_lock_held(&root) {
        recover_listed_logical_artifact_transactions_blocking(&root, &transactions);
    }
    Some(reconciled)
}

/// Hands the full-root rescan that this commit would run inline to the
/// background refresh, and reports whether the commit can use the index now.
///
/// An inline rescan lists every thread directory under this process's
/// admission. On a root with a million files that held one commit, and every
/// other artifact write in the process, for over a minute in a fresh process
/// and about a second each time a root at its count limit asked for a
/// near-limit rescan. A tool result waits for its artifact, so the model
/// waited too.
///
/// A root with no usable index starts from an empty one that the refresh fills
/// one directory at a time; a usable index is kept and refreshed. Until the
/// refresh finishes the index undercounts evictable artifacts, exactly as it
/// already does for another process's writes: quota enforcement evicts less
/// than it should, never the wrong artifact, and catches up afterwards. It does
/// not decide whether an artifact exists or can be read.
///
/// Returns false, leaving the rebuild inline, without a runtime, for a
/// scan-only root, and once deferred rebuilds have repeatedly failed to finish.
fn defer_inline_retention_rebuild(root: &Path) -> bool {
    if tokio::runtime::Handle::try_current().is_err() {
        return false;
    }
    {
        let mut registry = lock_retention_registry();
        if !registry.roots.contains_key(root)
            && insert_dirty_root(&mut registry, root.to_path_buf()).is_none()
        {
            return false;
        }
        registry.access_clock = registry.access_clock.saturating_add(1);
        let access = registry.access_clock;
        let Some(state) = registry.roots.get_mut(root) else {
            return false;
        };
        state.last_access = access;
        match &mut state.mode {
            RetentionRootMode::Indexed(index) => {
                // A rescan is already under way, or one ran recently enough.
                if index.background_reconciliation_pending
                    || state.last_deferred_reconciliation.is_some_and(|scheduled| {
                        scheduled.elapsed() < DEFERRED_RETENTION_RECONCILIATION_INTERVAL
                    })
                {
                    return true;
                }
                index.background_reconciliation_pending = true;
            }
            RetentionRootMode::Dirty => {
                if state.unfinished_deferred_rebuilds >= MAX_UNFINISHED_DEFERRED_REBUILDS {
                    state.unfinished_deferred_rebuilds = 0;
                    return false;
                }
                let Some(generation) = next_index_generation() else {
                    return false;
                };
                state.generation = generation;
                state.mode = RetentionRootMode::Indexed(RetentionIndex {
                    background_reconciliation_pending: true,
                    ..Default::default()
                });
                state.unfinished_deferred_rebuilds += 1;
            }
            RetentionRootMode::Reconciling { .. } | RetentionRootMode::ScanOnly { .. } => {
                return false;
            }
        }
        // This rescan also picks up other processes' writes.
        let now = std::time::Instant::now();
        state.last_deferred_reconciliation = Some(now);
        state.last_external_reconciliation = Some(now);
    }
    if schedule_background_retention_reconciliation(root) {
        tracing::info!(target: "codex_retention_pressure",
            root = %root.display(),
            "artifact retention rescan deferred to the background; the commit continues"
        );
        return true;
    }
    // Nothing will fill or refresh the index; do not leave it marked pending.
    let mut registry = lock_retention_registry();
    transition_current_root_to_dirty(&mut registry, root);
    false
}

fn record_slow_artifact_commit_phase(root: &Path, phase: &'static str, started: std::time::Instant) {
    let elapsed = started.elapsed();
    if elapsed >= SLOW_ARTIFACT_COMMIT_PHASE {
        tracing::warn!(target: "codex_retention_pressure",
            root = %root.display(),
            phase,
            elapsed_ms = %elapsed.as_millis(),
            "a canonical artifact commit phase was slow; tool results wait for their artifact"
        );
    }
}

/// Periodic reconciliation only corrects drift in an index that deltas keep
/// current, so the triggering commit keeps that index and the rescan runs
/// afterwards. Returns false without a runtime.
fn schedule_background_retention_reconciliation(root: &Path) -> bool {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    runtime.spawn(refresh_indexed_retention_root(root.to_path_buf()));
    true
}

/// Rescans an indexed root one thread directory at a time while the index
/// stays in use. A whole-root rebuild held this process's admission for the
/// full scan, so the process's own artifact writes waited seconds behind it.
/// Each directory is now listed and applied under that admission alone, so a
/// write waits for at most one directory listing, and another process's write
/// not at all. Deltas keep applying between directories, and generation and
/// mode stay unchanged, so tokens captured before the rescan remain valid.
async fn refresh_indexed_retention_root(root: PathBuf) {
    let (root, semaphore) = match retention_sweep_admission(&root).await {
        Ok(admission) => admission,
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            return;
        }
    };
    let Ok(admission) = Arc::clone(&semaphore).acquire_owned().await else {
        return;
    };
    let begin_root = root.clone();
    let Ok(Some((generation, capacity, directories))) = tokio::task::spawn_blocking(move || {
        let _admission = admission;
        begin_retention_refresh_blocking(&begin_root)
    })
    .await
    else {
        return;
    };
    let refresh_started = std::time::Instant::now();
    let directory_count = directories.len();
    let mut transactions = Vec::new();
    for directory in directories {
        let Ok(admission) = Arc::clone(&semaphore).acquire_owned().await else {
            return;
        };
        let step_root = root.clone();
        let transaction_budget = capacity.saturating_sub(transactions.len());
        let step = tokio::task::spawn_blocking(move || {
            let _admission = admission;
            refresh_retention_directory_step_blocking(
                &step_root,
                generation,
                &directory,
                capacity,
                transaction_budget,
            )
        })
        .await;
        let Ok(Some(listed_transactions)) = step else {
            return;
        };
        transactions.extend(listed_transactions);
    }
    let finish_root = root.clone();
    if let Ok(over_limit) = tokio::task::spawn_blocking(move || {
        finish_retention_refresh_blocking(&finish_root, generation)
    }).await {
        // Reuse the existing bounded enforcement owner. It rechecks current
        // quotas, writer locks and protection after taking its own permit.
        schedule_normalized_retention_drains(&root, over_limit);
    }
    // The cost a commit would have paid inline before rescans were deferred.
    tracing::info!(target: "codex_retention_pressure",
        root = %root.display(),
        directories = directory_count,
        elapsed_ms = %refresh_started.elapsed().as_millis(),
        "background artifact retention rescan finished"
    );
    if transactions.is_empty() {
        return;
    }
    let Some(permit) = retention_sweep_permit(&root).await else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        recover_listed_logical_artifact_transactions_blocking(&root, &transactions);
    })
    .await;
}

/// Starts a due refresh: observes the shared generation it starts from and
/// lists the root. Returns the generation, capacity, and directories to list,
/// including indexed directories that have since been removed.
fn begin_retention_refresh_blocking(root: &Path) -> Option<(u64, usize, BTreeSet<PathBuf>)> {
    let (generation, capacity) = {
        let registry = lock_retention_registry();
        let state = registry.roots.get(root)?;
        // A rebuild that replaced the index since scheduling also cleared this.
        let RetentionRootMode::Indexed(index) = &state.mode else {
            return None;
        };
        if !index.background_reconciliation_pending {
            return None;
        }
        (state.generation, MAX_RETENTION_INDEX_RECORDS)
    };
    if let Err(error) = observe_retention_interprocess_generation(root) {
        // The stale mark stays set, so a later pass rescans.
        tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention generation is unavailable");
    }
    // Complete the root listing before any refresh step updates the index.
    // Store it directly in the ordered set that the async loop will consume.
    let mut directories = BTreeSet::new();
    let listed = visit_retention_thread_directories_blocking(root, |path| {
        directories.insert(path);
    });
    let mut registry = lock_retention_registry();
    let state = registry.roots.get_mut(root)?;
    if state.generation != generation {
        return None;
    }
    if listed.is_err() {
        // Like a failed rebuild, an unreadable root leaves no usable index.
        state.unfinished_deferred_rebuilds = MAX_UNFINISHED_DEFERRED_REBUILDS;
        transition_current_root_to_dirty(&mut registry, root);
        return None;
    }
    let RetentionRootMode::Indexed(index) = &state.mode else {
        return None;
    };
    directories.extend(index.threads.keys().cloned());
    Some((generation, capacity, directories))
}

/// Lists one directory and applies it to the live index, unless a rebuild has
/// replaced that index since the refresh began. Returns the listed transactions,
/// or `None` when the refresh must stop.
fn refresh_retention_directory_step_blocking(
    root: &Path,
    generation: u64,
    directory: &Path,
    capacity: usize,
    transaction_budget: usize,
) -> Option<Vec<PathBuf>> {
    let listing =
        list_thread_retention_directory_blocking(directory, Some(capacity), transaction_budget);
    let mut registry = lock_retention_registry();
    let state = registry.roots.get_mut(root)?;
    if state.generation != generation {
        return None;
    }
    let RetentionRootMode::Indexed(index) = &mut state.mode else {
        return None;
    };
    let listing = match listing {
        Ok(Some(listing)) if !listing.over_budget => Some(listing),
        Ok(None) => Some(ThreadRetentionListing {
            records: Vec::new(),
            transactions: Vec::new(),
            candidates: 0,
            over_budget: false,
        }),
        Ok(Some(_)) | Err(_) => None,
    };
    if let Some(listing) = listing
        && apply_thread_retention_listing(index, directory, listing.records)
        && index.records.len() <= capacity
    {
        return Some(listing.transactions);
    }
    // Like a failed or oversized rebuild, this leaves no usable index. Only
    // the inline scan can classify the root as scan-only, so it runs next.
    state.unfinished_deferred_rebuilds = MAX_UNFINISHED_DEFERRED_REBUILDS;
    transition_current_root_to_dirty(&mut registry, root);
    None
}

fn finish_retention_refresh_blocking(root: &Path, generation: u64) -> BTreeSet<PathBuf> {
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        return BTreeSet::new();
    };
    if state.generation != generation {
        return BTreeSet::new();
    }
    let RetentionRootMode::Indexed(index) = &mut state.mode else {
        return BTreeSet::new();
    };
    index.logical_mutations_since_reconciliation = 0;
    index.near_limit_reconciled = index.is_near_limit();
    index.near_limit_pending = false;
    index.background_reconciliation_pending = false;
    state.unfinished_deferred_rebuilds = 0;

    let mut over_limit = index.threads.iter()
        .filter(|(_, thread)| {
            thread.unprotected > max_retained_artifacts_per_thread()
                || thread.unprotected_bytes > MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
        })
        .map(|(directory, _)| directory.clone())
        .collect::<BTreeSet<_>>();
    // Any indexed thread triggers the global pass. Choose the oldest eligible
    // family when a root-only overage would otherwise have no drain owner.
    if over_limit.is_empty()
        && (index.unprotected > max_retained_artifacts_total()
            || index.unprotected_bytes > MAX_RETAINED_ARTIFACT_BYTES_TOTAL)
        && let Some((_, path)) = index.global_order.first()
        && let Some(record) = index.records.get(path)
    {
        over_limit.insert(record.thread_directory.clone());
    }
    over_limit
}

/// Replaces one thread directory's records with its listing. A record that a
/// streaming write published after the listing was taken keeps that state.
fn apply_thread_retention_listing(
    index: &mut RetentionIndex,
    directory: &Path,
    records: Vec<ArtifactRetentionRecord>,
) -> bool {
    let listed = records
        .into_iter()
        .map(|record| (record.path.clone(), record))
        .collect::<BTreeMap<_, _>>();
    // Records that vanished or gained protection leave the index, without
    // scanning unrelated thread directories.
    let vanished = index
        .records
        .range(directory.to_path_buf()..)
        .take_while(|(path, _)| path.starts_with(directory))
        .filter(|(path, record)| {
            record.thread_directory.as_path() == directory && !listed.contains_key(*path)
        })
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    for path in vanished {
        index.remove(&path);
    }
    for (path, record) in listed {
        if index
            .records
            .get(&path)
            .is_some_and(|indexed| indexed.modified > record.modified)
        {
            continue;
        }
        if !index.insert(record) {
            return false;
        }
    }
    true
}

/// Corrects one thread directory's records after its protection markers
/// changed. Only an indexed root has records to correct.
fn refresh_retention_thread_directory_blocking(root: &Path, directory: &Path) -> RetentionModeKind {
    let (generation, capacity) = {
        let registry = lock_retention_registry();
        let Some(state) = registry.roots.get(root) else {
            return RetentionModeKind::Dirty;
        };
        if !matches!(state.mode, RetentionRootMode::Indexed(_)) {
            return root_mode_kind(&state.mode);
        }
        (state.generation, MAX_RETENTION_INDEX_RECORDS)
    };
    let listing = list_thread_retention_directory_blocking(directory, Some(capacity), 0);
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        return RetentionModeKind::Dirty;
    };
    let mode = root_mode_kind(&state.mode);
    if state.generation != generation {
        return mode;
    }
    let RetentionRootMode::Indexed(index) = &mut state.mode else {
        return mode;
    };
    let records = match listing {
        Ok(Some(listing)) if !listing.over_budget => Some(listing.records),
        Ok(None) => Some(Vec::new()),
        Ok(Some(_)) | Err(_) => None,
    };
    if let Some(records) = records
        && apply_thread_retention_listing(index, directory, records)
        && index.records.len() <= capacity
    {
        if !index.is_near_limit() {
            index.near_limit_reconciled = false;
        } else if !index.near_limit_reconciled {
            index.near_limit_pending = true;
        }
        return RetentionModeKind::Indexed;
    }
    transition_current_root_to_dirty(&mut registry, root);
    RetentionModeKind::Dirty
}

/// Recovers transactions that a scan without the shared lock listed. The caller
/// now holds that lock, so a marker still present belongs to no running commit.
/// The scan may have indexed such a family mid-commit or before recovery
/// changed it, so each family is observed again.
fn recover_listed_logical_artifact_transactions_blocking(root: &Path, artifacts: &[PathBuf]) {
    for path in artifacts {
        let token = capture_retention_token(path.parent().unwrap_or_else(|| Path::new(".")));
        if reconcile_logical_artifact_transaction(path).is_err() {
            let mut registry = lock_retention_registry();
            transition_current_root_to_dirty(&mut registry, root);
            return;
        }
        match artifact_retention_record_blocking(path) {
            Ok(Some(record)) => {
                publish_known_record(&token, record);
            }
            Ok(None) => {
                publish_known_remove(&token, path, false);
            }
            Err(_) => reject_stale_delta(&token),
        }
    }
}

/// Another process's writes leave this process's index incomplete rather than
/// wrong: its own deltas still apply. Like periodic drift, the rescan that
/// picks those writes up runs after the triggering commit. Returns false when
/// the root has no usable index or is near a limit and must reconcile inline.
///
/// Every permit acquisition, in any process, marks the other processes'
/// indexes stale. Rescanning after each such change kept a full-root scan
/// running whenever several processes were active. These rescans therefore run
/// at most once per interval; until then the stale mark stays set and the index
/// only undercounts other processes' evictable bytes.
fn defer_external_retention_reconciliation(root: &Path) -> bool {
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        return false;
    };
    let recently_rescanned = state
        .last_external_reconciliation
        .is_some_and(|scheduled| scheduled.elapsed() < EXTERNAL_RETENTION_RECONCILIATION_INTERVAL);
    let RetentionRootMode::Indexed(index) = &mut state.mode else {
        return false;
    };
    if index.near_limit_pending {
        return false;
    }
    if !index.background_reconciliation_pending && !recently_rescanned {
        if !schedule_background_retention_reconciliation(root) {
            return false;
        }
        index.background_reconciliation_pending = true;
        state.last_external_reconciliation = Some(std::time::Instant::now());
    }
    true
}


fn invalidate_root_after_ambiguous_failure(root: &Path) {
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        let _ = insert_dirty_root(&mut registry, root.to_path_buf());
        return;
    };
    match &mut state.mode {
        RetentionRootMode::Dirty => {
            if let Some(generation) = next_index_generation() {
                state.generation = generation;
            }
        }
        RetentionRootMode::Reconciling { invalidated } => *invalidated = true,
        RetentionRootMode::ScanOnly { .. } => {}
        RetentionRootMode::Indexed(_) => {
            if let Some(generation) = next_index_generation() {
                state.generation = generation;
                state.mode = RetentionRootMode::Dirty;
            }
        }
    }
}

fn enforce_indexed_thread_retention_blocking(
    root: &Path,
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> bool {
    let directory = normalized_retention_path(directory);
    let keep_path = normalized_retention_path(keep_path);
    let mut cursor: Option<PathBuf> = None;
    loop {
        let candidate = {
            let registry = lock_retention_registry();
            let Some(state) = registry.roots.get(root) else {
                return false;
            };
            let RetentionRootMode::Indexed(index) = &state.mode else {
                return false;
            };
            let (thread_bytes, thread_unprotected) = index.thread_cache_totals(&directory);
            if thread_unprotected.saturating_add(reserved_artifacts)
                <= max_retained_artifacts_per_thread()
                && thread_bytes.saturating_add(reserved_bytes)
                    <= MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
            {
                return true;
            }
            let reason = pressure::EvictionReason {
                scope: "thread",
                artifact_count_limit: thread_unprotected.saturating_add(reserved_artifacts) > max_retained_artifacts_per_thread(),
                logical_storage_byte_limit: thread_bytes.saturating_add(reserved_bytes) > MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
            };
            index.threads.get(&directory).and_then(|thread| {
                use std::ops::Bound::{Excluded, Unbounded};
                let lower = cursor.as_deref().map_or(Unbounded, Excluded);
                thread.unprotected_paths.range::<Path, _>((lower, Unbounded)).find_map(|path| {
                    let record = index.records.get(path)?;
                    (!record.protected && path != &keep_path).then(
                        || {
                            (
                                path.clone(),
                                reason,
                                RetentionIndexToken {
                                    root: root.to_path_buf(),
                                    generation: Some(state.generation),
                                    starting_mode: RetentionModeKind::Indexed,
                                },
                            )
                        },
                    )
                })
            })
        };
        let Some((path, reason, token)) = candidate else {
            return true;
        };
        if budget.spent() {
            budget.thread_backlog = true;
            return true;
        }
        budget.attempted += 1;
        cursor = Some(path.clone());
        match remove_inactive_output_path_blocking(path.clone(), reason, &mut budget.family_inventory) {
            InactiveRemovalOutcome::RemovedOrAbsent => {
                budget.removed += 1;
                publish_known_remove(&token, &path, true);
            }
            InactiveRemovalOutcome::Active => {}
            InactiveRemovalOutcome::Ambiguous(error) => {
                tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact removal remained ambiguous");
                invalidate_root_after_ambiguous_failure(root);
                return false;
            }
        }
    }
}

fn enforce_indexed_global_retention_blocking(
    root: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> bool {
    let keep_path = normalized_retention_path(keep_path);
    let mut cursor: Option<(SystemTime, PathBuf)> = None;
    loop {
        let candidate = {
            let registry = lock_retention_registry();
            let Some(state) = registry.roots.get(root) else {
                return false;
            };
            let RetentionRootMode::Indexed(index) = &state.mode else {
                return false;
            };
            if index.unprotected.saturating_add(reserved_artifacts)
                <= max_retained_artifacts_total()
                && index.unprotected_bytes.saturating_add(reserved_bytes)
                    <= MAX_RETAINED_ARTIFACT_BYTES_TOTAL
            {
                return true;
            }
            let reason = pressure::EvictionReason {
                scope: "global",
                artifact_count_limit: index.unprotected.saturating_add(reserved_artifacts) > max_retained_artifacts_total(),
                logical_storage_byte_limit: index.unprotected_bytes.saturating_add(reserved_bytes) > MAX_RETAINED_ARTIFACT_BYTES_TOTAL,
            };
            use std::ops::Bound::{Excluded, Unbounded};
            let lower = cursor.as_ref().map_or(Unbounded, Excluded);
            index.global_order.range::<(SystemTime, PathBuf), _>((lower, Unbounded)).find_map(|(modified, path)| {
                let record = index.records.get(path)?;
                (!record.protected && path != &keep_path).then(|| {
                    (
                        (*modified, path.clone()),
                        reason,
                        RetentionIndexToken {
                            root: root.to_path_buf(),
                            generation: Some(state.generation),
                            starting_mode: RetentionModeKind::Indexed,
                        },
                    )
                })
            })
        };
        let Some((key, reason, token)) = candidate else {
            return true;
        };
        if budget.spent() {
            budget.global_backlog = true;
            return true;
        }
        budget.attempted += 1;
        let path = key.1.clone();
        cursor = Some(key);
        match remove_inactive_output_path_blocking(path.clone(), reason, &mut budget.family_inventory) {
            InactiveRemovalOutcome::RemovedOrAbsent => {
                budget.removed += 1;
                publish_known_remove(&token, &path, true);
            }
            InactiveRemovalOutcome::Active => {}
            InactiveRemovalOutcome::Ambiguous(error) => {
                tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact removal remained ambiguous");
                invalidate_root_after_ambiguous_failure(root);
                return false;
            }
        }
    }
}

/// Thread directories whose root's backlog is being drained, by root. A root
/// has at most one drain task in this process; later passes add to its set.
static RETENTION_DRAINS: StdMutex<BTreeMap<PathBuf, BTreeSet<PathBuf>>> =
    StdMutex::new(BTreeMap::new());

fn lock_retention_drains() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, BTreeSet<PathBuf>>> {
    RETENTION_DRAINS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Hands the eviction that a bounded pass left over to a background drain.
/// Returns false without a runtime, where the caller keeps evicting itself.
fn schedule_retention_drain(root: &Path, directory: &Path) -> bool {
    schedule_normalized_retention_drains(root, BTreeSet::from([normalized_retention_path(directory)]))
}

fn schedule_normalized_retention_drains(root: &Path, directories: BTreeSet<PathBuf>) -> bool {
    if directories.is_empty() {
        return true;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let mut drains = lock_retention_drains();
    if let Some(pending) = drains.get_mut(root) {
        pending.extend(directories);
        return true;
    }
    drains.insert(root.to_path_buf(), directories);
    drop(drains);
    runtime.spawn(drain_retention_backlog(root.to_path_buf()));
    true
}

fn next_retention_drain_directory(root: &Path) -> Option<PathBuf> {
    let mut drains = lock_retention_drains();
    let directory = drains.get_mut(root)?.pop_first();
    if directory.is_none() {
        drains.remove(root);
    }
    directory
}

/// Releases the root for a later drain if the task ends before its work does.
struct RetentionDrainGuard {
    root: PathBuf,
    finished: bool,
}

impl Drop for RetentionDrainGuard {
    fn drop(&mut self) {
        if !self.finished {
            lock_retention_drains().remove(&self.root);
        }
    }
}

/// Evicts what bounded passes left over, one batch per hold of the shared lock.
/// Each batch takes this process's admission and the shared lock like any
/// commit, then rests, so a commit in this or another process waits for at most
/// one batch, never for the whole backlog. Eviction rechecks protection and
/// writer locks for every artifact exactly as an inline pass does.
async fn drain_retention_backlog(root: PathBuf) {
    let mut guard = RetentionDrainGuard { root: root.clone(), finished: false };
    let started = std::time::Instant::now();
    let (mut batches, mut evicted) = (0_usize, 0_usize);
    loop {
        tokio::time::sleep(RETENTION_EVICTION_DRAIN_REST).await;
        let Some(directory) = next_retention_drain_directory(&root) else {
            guard.finished = true;
            break;
        };
        let Some(permit) = retention_sweep_permit(&root).await else {
            break;
        };
        let batch_directory = directory.clone();
        let Ok(Ok(budget)) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut budget = EvictionBudget::new();
            enforce_retention_pass_blocking(
                &batch_directory,
                &batch_directory.join(".drain"),
                0,
                0,
                &mut budget,
            )
            .map(|_| budget)
        })
        .await
        else {
            break;
        };
        batches += 1;
        evicted += budget.removed;
        // A batch that evicted nothing met only active artifacts; a later pass retries.
        if budget.backlog()
            && budget.removed > 0
            && let Some(pending) = lock_retention_drains().get_mut(&root)
        {
            pending.insert(directory);
        }
    }
    tracing::info!(target: "codex_retention_pressure",
        root = %root.display(),
        batches,
        evicted,
        elapsed_ms = %started.elapsed().as_millis(),
        "background artifact retention drain finished"
    );
}

async fn enforce_retention(directory: &Path, keep_path: &Path) {
    let token = match capture_retention_token_async(directory).await {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention preparation failed");
            return;
        }
    };
    let Some(permit) = retention_sweep_permit_for_directory(directory).await else {
        reject_stale_delta(&token);
        return;
    };
    let directory = directory.to_path_buf();
    let keep_path = keep_path.to_path_buf();
    let failure_token = token.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        publish_observed_path_blocking(&token, &keep_path);
        let _ = enforce_retention_locked_blocking(&directory, &keep_path, 0, 0);
    })
    .await
    {
        reject_stale_delta(&failure_token);
        tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention worker failed");
    }
}

async fn enforce_retention_after_observation(
    directory: &Path,
    path: &Path,
    token: &RetentionIndexToken,
) {
    let Some(permit) = retention_sweep_permit(&token.root).await else {
        reject_stale_delta(token);
        return;
    };
    let directory = directory.to_path_buf();
    let path = path.to_path_buf();
    let token = token.clone();
    let failure_token = token.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        publish_observed_path_blocking(&token, &path);
        let _ = enforce_retention_locked_blocking(&directory, &path, 0, 0);
    })
    .await
    {
        reject_stale_delta(&failure_token);
        tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention worker failed");
    }
}

async fn enforce_retention_after_upsert(
    directory: &Path,
    path: &Path,
    token: &RetentionIndexToken,
) {
    let Some(permit) = retention_sweep_permit(&token.root).await else {
        reject_stale_delta(token);
        return;
    };
    let directory = directory.to_path_buf();
    let path = path.to_path_buf();
    let token = token.clone();
    let failure_token = token.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        match artifact_retention_record_blocking(&path) {
            Ok(Some(record)) => publish_known_record(&token, record),
            Ok(None) => publish_known_remove(&token, &path, false),
            Err(_) => reject_stale_delta(&token),
        }
        let _ = enforce_retention_locked_blocking(&directory, &path, 0, 0);
    })
    .await
    {
        reject_stale_delta(&failure_token);
        tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact retention worker failed");
    }
}

/// A thread directory stays addressable only while its thread can be resumed:
/// `read_tool_output` resolves the caller's own directory, and only a rollout
/// can bring that caller back. Without one, the directory's protection markers
/// pin it forever, growing the shared root's disk use and the cost of every
/// full-root rescan (protected records are not indexed, so they no longer
/// exhaust the index). The grace period keeps live threads whose rollout is not
/// materialized, in any process, out of reach.
const UNRESUMABLE_THREAD_ARTIFACT_GRACE: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);
const UNRESUMABLE_THREAD_ARTIFACT_SWEEP_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);
const UNRESUMABLE_THREAD_ARTIFACT_BATCH: usize = 64;
const ARTIFACT_RECLAIM_QUARANTINE: &str = ".reclaimed-thread-artifacts";
const UNRESUMABLE_THREAD_ARTIFACT_MOVE_BUDGET: std::time::Duration =
    std::time::Duration::from_millis(250);

/// Measurement follows the actual move owner into blocking removal, including
/// cancellation. Release the existing lock before publishing its observed window.
struct ReclaimMoveOwner {
    file: Option<File>,
    observed: Option<(std::time::Instant, u64, usize)>,
}

impl ReclaimMoveOwner {
    fn new(file: File, candidates: usize) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
            .then(|| {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_lock_acquired",
                    batch_id = id, candidates);
                (std::time::Instant::now(), id, candidates)
            });
        Self { file: Some(file), observed }
    }
}

impl Drop for ReclaimMoveOwner {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Some((started, id, candidates)) = self.observed {
            tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_lock_released",
                batch_id = id, candidates, elapsed_us = started.elapsed().as_micros() as u64);
        }
    }
}

/// Starts a background reclaim at most once per sweep interval per home.
pub fn spawn_unresumable_thread_artifact_reclaim(
    codex_home: PathBuf,
    active_thread_id: String,
) {
    static LAST_SWEEPS: StdMutex<BTreeMap<PathBuf, std::time::Instant>> =
        StdMutex::new(BTreeMap::new());
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    {
        let mut last_sweeps = LAST_SWEEPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last_sweeps
            .get(&codex_home)
            .is_some_and(|started| started.elapsed() < UNRESUMABLE_THREAD_ARTIFACT_SWEEP_INTERVAL)
        {
            return;
        }
        last_sweeps.insert(codex_home.clone(), std::time::Instant::now());
    }
    runtime.spawn(async move {
        let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        if observed.is_some() {
            tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_started");
        }
        let reclaimed = reclaim_unresumable_thread_artifacts(
            &codex_home,
            &active_thread_id,
            SystemTime::now(),
        )
        .await;
        if let Some(started) = observed {
            tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_finished",
                elapsed_us = started.elapsed().as_micros() as u64,
                removed = reclaimed.as_ref().copied().unwrap_or(0), success = reclaimed.is_ok());
        }
        match reclaimed {
            Ok(0) => {}
            Ok(removed) => tracing::info!(target: "codex_core::tools::command_output_artifact", removed, "reclaimed artifacts of unresumable threads"),
            Err(error) => tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "unresumable thread artifact reclaim failed"),
        }
    });
}

async fn reclaim_unresumable_thread_artifacts(
    codex_home: &Path,
    active_thread_id: &str,
    now: SystemTime,
) -> std::io::Result<usize> {
    let mut removed = 0;
    for directory in ["tool-output", "command-output"] {
        removed += reclaim_unresumable_thread_artifacts_under_root(
            codex_home, codex_home.join(directory), active_thread_id, now,
        ).await?;
    }
    Ok(removed)
}

async fn reclaim_unresumable_thread_artifacts_under_root(
    codex_home: &Path,
    root: PathBuf,
    active_thread_id: &str,
    now: SystemTime,
) -> std::io::Result<usize> {
    // Candidate discovery needs no movement exclusion. Actual absence is
    // established by one fresh inventory after acquiring that exclusion.
    let scan_root = root.clone();
    let active_thread_id = active_thread_id.to_string();
    let (idle, mut removed) = run_blocking_artifact_io(move || {
        let removed = recover_reclaimed_artifact_directories(&scan_root)?;
        let idle = idle_thread_artifact_directories(&scan_root, &active_thread_id, now)?;
        Ok((idle, removed))
    })
    .await?;
    let mut idle = idle;
    if !idle.is_empty() {
        // Avoid holding residency or walking thousands of contents for old
        // but resumable threads. This unlocked inventory is a hint only; a
        // directory selected for deletion still needs fresh fenced proof.
        let ids = idle.iter().filter_map(|id| codex_protocol::ThreadId::from_string(id).ok())
            .collect::<Vec<_>>();
        let mut inventory = codex_rollout::ThreadRolloutInventory::scan(codex_home, &ids).await;
        let mut candidates = Vec::new();
        for thread_id in idle {
            let Ok(id) = codex_protocol::ThreadId::from_string(&thread_id) else {
                continue;
            };
            if !matches!(inventory.take_paths(id).await, Ok(paths) if !paths.is_empty()) {
                candidates.push(thread_id);
            }
        }
        idle = candidates;
    }
    tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_discovery",
        eligible_directories = idle.len());
    // Preserve complete discovery outside movement ownership. Process every
    // candidate in bounded batches instead of starving entries behind a kept
    // prefix on every daily sweep.
    for batch in idle.chunks(UNRESUMABLE_THREAD_ARTIFACT_BATCH) {
        removed += reclaim_unresumable_thread_artifact_batch(
            codex_home, root.clone(), now, batch.to_vec(),
        ).await?;
        tokio::task::yield_now().await;
    }
    Ok(removed)
}

async fn reclaim_unresumable_thread_artifact_batch(
    codex_home: &Path,
    root: PathBuf,
    now: SystemTime,
    idle: Vec<String>,
) -> std::io::Result<usize> {
    // Payload writers and attachment hold shared residency. Prove the age
    // of every file under exclusive residency, but without rollout move or
    // retention ownership. A directory with many files is still reclaimable.
    let home = codex_home.to_path_buf();
    let scan_root = root.clone();
    let idle = run_blocking_artifact_io(move || {
        let mut eligible = Vec::new();
        for thread_id in idle {
            let Ok(residency) = artifact_residency_file(&home, &thread_id, true) else {
                continue;
            };
            let directory = scan_root.join(&thread_id);
            let Some(modified) = reclaim_aged_directory_mtime(&directory, now) else {
                continue;
            };
            // Appending an existing file does not refresh directory mtime.
            let contents_aged = std::fs::read_dir(&directory).is_ok_and(|mut entries| {
                entries.all(|entry| entry.is_ok_and(|entry| {
                    std::fs::symlink_metadata(entry.path()).is_ok_and(|metadata| {
                        metadata.is_file()
                            && !metadata_is_reparse_point(&metadata)
                            && reclaim_old_timestamp(&metadata, now).is_some()
                    })
                }))
            });
            if contents_aged && reclaim_aged_directory_mtime(&directory, now) == Some(modified) {
                eligible.push((thread_id, residency, modified));
            }
        }
        Ok(eligible)
    }).await?;
    if idle.is_empty() {
        return Ok(0);
    }

    // Provision a same-filesystem private destination before move ownership.
    let retire_root = root.join(ARTIFACT_RECLAIM_QUARANTINE);
    let create_retire_root = retire_root.clone();
    run_blocking_artifact_io(move || {
        match std::fs::create_dir(&create_retire_root) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&create_retire_root)?;
                if metadata.is_dir() && !metadata_is_reparse_point(&metadata) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }).await?;

    // Residency acquisition is nonblocking above, and move acquisition here
    // is a try-lock, so this ordering cannot deadlock with rollout operations.
    let Some(move_owner) = codex_rollout::try_lock_rollout_moves(codex_home).await? else {
        return Ok(0);
    };
    let move_owner = ReclaimMoveOwner::new(move_owner, idle.len());
    let deadline = tokio::time::Instant::now() + UNRESUMABLE_THREAD_ARTIFACT_MOVE_BUDGET;
    // Reserve time to acquire retention and rename the validated prefix.
    let validation_deadline = deadline - std::time::Duration::from_millis(75);
    let Ok(delete_staging) = tokio::time::timeout_at(
        deadline,
        codex_rollout::has_recoverable_delete_staging(codex_home),
    ).await else {
        return Ok(0);
    };
    if delete_staging? {
        return Ok(0);
    }
    let ids = idle.iter()
        .filter_map(|(id, ..)| codex_protocol::ThreadId::from_string(id).ok())
        .collect::<Vec<_>>();
    let Ok(mut inventory) = tokio::time::timeout_at(
        deadline,
        codex_rollout::ThreadRolloutInventory::scan(codex_home, &ids),
    ).await else {
        tracing::trace!(target: "codex_storage_runtime", stage = "cleanup_inventory_timeout");
        return Ok(0);
    };
    // An incomplete traversal cannot prove absence for ANY candidate.
    if !inventory.is_complete() {
        return Ok(0);
    }
    let mut unresumable = Vec::new();
    for (thread_id, residency, modified) in idle {
        // Before the first positive decision there is no admitted work to
        // preserve. Once one exists, stop in time to publish the prefix.
        let check_deadline = if unresumable.is_empty() { deadline } else { validation_deadline };
        if tokio::time::Instant::now() >= check_deadline {
            break;
        }
        // Explicit-path resume has durable ownership outside the home-local
        // discovery roots. Its provenance is not proof of unresumability.
        if !matches!(
            tokio::time::timeout_at(
                check_deadline,
                tokio::fs::try_exists(
                    codex_home
                        .join("tool-output-residency")
                        .join(format!("{thread_id}.external-rollout")),
                ),
            ).await,
            Ok(Ok(false))
        ) {
            continue;
        }
        let id = codex_protocol::ThreadId::from_string(&thread_id)
            .map_err(std::io::Error::other)?;
        if matches!(tokio::time::timeout_at(check_deadline, inventory.take_paths(id)).await,
            Ok(Ok(paths)) if paths.is_empty()) {
            unresumable.push((thread_id, residency, modified));
        }
    }
    if unresumable.is_empty() {
        return Ok(0);
    }
    let Ok(Some((lock_root, process_permit))) =
        tokio::time::timeout_at(deadline, retention_process_admission(&root)).await
    else {
        return Ok(0);
    };
    run_blocking_artifact_io(move || {
        let moved = {
            let _move_owner = move_owner;
            let _permit = match retention_sweep_permit_blocking_with_deadline(
                &lock_root, process_permit, Some(deadline),
            ) {
                Ok(permit) => permit,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return Ok(0),
                Err(error) => {
                    record_retention_sweep_permit_failure(&lock_root, &error);
                    return Ok(0);
                }
            };
            let mut moved = Vec::new();
            for (thread_id, _residency, modified) in unresumable {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                let source = root.join(&thread_id);
                // Another retention owner can create/remove directory entries
                // during the age scan. Exclusive residency precludes payload
                // writes, and a changed directory requires a new observation.
                if reclaim_aged_directory_mtime(&source, now) != Some(modified) {
                    continue;
                }
                let target = retire_root.join(uuid::Uuid::new_v4().to_string());
                #[cfg(windows)]
                let _cache_mutation = immutable_snapshot_cache::shared().mutating(&source);
                match std::fs::rename(&source, &target) {
                    Ok(()) => {
                        // The namespace move proves removal from this owner;
                        // a stray missing file alone would not retire a sync.
                        lock_retention_registry().pending_sync.remove(&source);
                        moved.push(target);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => tracing::warn!(target: "codex_core::tools::command_output_artifact",
                        %error, %thread_id, "failed to retire artifacts of an unresumable thread"),
                }
            }
            if !moved.is_empty() && root.file_name().is_some_and(|name| name == "tool-output") {
                // Plain command logs do not participate in this snapshot index.
                let mut registry = lock_retention_registry();
                transition_current_root_to_dirty(&mut registry, &lock_root);
            }
            moved
        };
        // The live namespace no longer names these generations. Recursive
        // deletion can continue after all broad ownership has been released.
        Ok(moved.iter().filter(|path| remove_reclaimed_artifact_directory(path)).count())
    })
    .await
}

fn reclaim_old_timestamp(metadata: &std::fs::Metadata, now: SystemTime) -> Option<SystemTime> {
    let modified = metadata.modified().ok()?;
    (now.duration_since(modified).ok()? >= UNRESUMABLE_THREAD_ARTIFACT_GRACE).then_some(modified)
}

fn reclaim_aged_directory_mtime(directory: &Path, now: SystemTime) -> Option<SystemTime> {
    let metadata = std::fs::symlink_metadata(directory).ok()?;
    if !metadata.is_dir() || metadata_is_reparse_point(&metadata) {
        return None;
    }
    reclaim_old_timestamp(&metadata, now)
}

fn remove_reclaimed_artifact_directory(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else { return false };
    if !metadata.is_dir() || metadata_is_reparse_point(&metadata) {
        return false;
    }
    match std::fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(target: "codex_core::tools::command_output_artifact",
                %error, path = %path.display(), "failed to remove retired thread artifacts");
            false
        }
    }
}

fn recover_reclaimed_artifact_directories(root: &Path) -> std::io::Result<usize> {
    let quarantine = root.join(ARTIFACT_RECLAIM_QUARANTINE);
    let metadata = match std::fs::symlink_metadata(&quarantine) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() || metadata_is_reparse_point(&metadata) {
        return Ok(0);
    }
    let mut removed = 0;
    for entry in std::fs::read_dir(quarantine)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| uuid::Uuid::parse_str(name)
            .is_ok_and(|id| id.to_string() == name))
            && remove_reclaimed_artifact_directory(&entry.path())
        {
            removed += 1;
        }
    }
    Ok(removed)
}

fn idle_thread_artifact_directories(
    root: &Path,
    active_thread_id: &str,
    now: SystemTime,
) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut idle = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(thread_id) = entry.file_name().into_string() else {
            continue;
        };
        // Directories without valid thread IDs are not thread-owned.
        if thread_id == active_thread_id
            || codex_protocol::ThreadId::from_string(&thread_id).is_err()
        {
            continue;
        }
        let metadata = entry.metadata()?;
        if !metadata.is_dir() || metadata_is_reparse_point(&metadata) {
            continue;
        }
        if now
            .duration_since(metadata.modified()?)
            .is_ok_and(|idle_for| idle_for >= UNRESUMABLE_THREAD_ARTIFACT_GRACE)
        {
            idle.push(thread_id);
        }
    }
    Ok(idle)
}

fn publish_observed_path_blocking(token: &RetentionIndexToken, path: &Path) {
    match artifact_retention_record_blocking(path) {
        Ok(Some(record)) => {
            let Some(generation) = token.generation else {
                return;
            };
            let mut registry = lock_retention_registry();
            let Some(state) = registry.roots.get_mut(&token.root) else {
                transition_current_root_to_dirty(&mut registry, &token.root);
                return;
            };
            debug_assert_eq!(token.generation, Some(generation));
            match retention_delta_disposition(token, state) {
                RetentionDeltaDisposition::ApplyIndexed => {}
                RetentionDeltaDisposition::IgnoreScanOnly => return,
                RetentionDeltaDisposition::RejectCurrent => {
                    transition_current_root_to_dirty(&mut registry, &token.root);
                    return;
                }
                RetentionDeltaDisposition::RejectStale => {
                    transition_current_root_to_dirty(&mut registry, &token.root);
                    return;
                }
            }
            let invariant_failed = if let RetentionRootMode::Indexed(index) = &mut state.mode {
                !index.insert(record)
            } else {
                false
            };
            if invariant_failed {
                transition_current_root_to_dirty(&mut registry, &token.root);
            }
        }
        Ok(None) => {}
        Err(_) => reject_stale_delta(token),
    }
}

/// Evicts for one bounded hold of the shared lock. A root far over its limits is
/// not brought under them here: a commit needs room for its own artifact, not a
/// root that is fully within its limits, and tool results wait for the commit.
/// The remainder is evicted by a background drain, oldest first, one batch per
/// lock hold, so quotas are still enforced, just not in the commit's time. While
/// that backlog stands, the commit is not charged for it: it is the oldest
/// artifacts that go, never the one being committed.
fn enforce_retention_locked_blocking(
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
) -> Result<Option<RetentionUsage>, &'static str> {
    let started = std::time::Instant::now();
    let root = tool_output_root_for_directory(directory);
    let mut budget = EvictionBudget::new();
    let mut usage = enforce_retention_pass_blocking(
        directory, keep_path, reserved_bytes, reserved_artifacts, &mut budget,
    )?;
    let mut removed = budget.removed;
    let mut draining = false;
    while budget.backlog() {
        if schedule_retention_drain(&root, directory) {
            draining = true;
            break;
        }
        // Without a runtime nothing can drain: keep evicting here, as before.
        if budget.removed == 0 {
            break;
        }
        budget = EvictionBudget::new();
        usage = enforce_retention_pass_blocking(
            directory, keep_path, reserved_bytes, reserved_artifacts, &mut budget,
        )?;
        removed += budget.removed;
    }
    if !draining {
        return Ok(usage);
    }
    tracing::info!(target: "codex_retention_pressure",
        root = %root.display(),
        evicted = removed,
        elapsed_ms = %started.elapsed().as_millis(),
        thread_backlog = budget.thread_backlog,
        global_backlog = budget.global_backlog,
        "artifact retention is over its limits; this pass evicted one batch and the rest drains in the background"
    );
    let mut usage = usage.unwrap_or_else(|| retention_usage_locked_blocking(directory));
    if budget.thread_backlog {
        usage.thread_bytes = 0;
    }
    if budget.global_backlog {
        usage.global_bytes = 0;
    }
    Ok(Some(usage))
}

fn enforce_retention_pass_blocking(
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> Result<Option<RetentionUsage>, &'static str> {
    let root = tool_output_root_for_directory(directory);
    let shared_lock_held = retention_shared_lock_held(&root);
    if reconcile_logical_artifact_transaction(keep_path).is_err() {
        let mut registry = lock_retention_registry();
        transition_current_root_to_dirty(&mut registry, &root);
        return Ok(None);
    }
    let mut external_generation_changed = take_retention_interprocess_index_stale(&root);
    if external_generation_changed && defer_external_retention_reconciliation(&root) {
        // The scheduled pass consumes the flag.
        mark_retention_interprocess_index_stale(&root);
        external_generation_changed = false;
    }
    // A forced rebuild also recovers other threads' interrupted transactions.
    let Some(mode) = prepare_retention_mode_blocking(&root, external_generation_changed) else {
        // Do not let byte headroom substitute for the skipped count check.
        return Err("artifact retention changed during the quota scan");
    };
    if shared_lock_held && !retention_shared_lock_held(&root) {
        return Ok(None);
    }
    match mode {
        RetentionModeKind::Indexed => {
            if !enforce_indexed_thread_retention_blocking(
                &root,
                directory,
                keep_path,
                reserved_bytes,
                reserved_artifacts,
                budget,
            ) {
                return Ok(None);
            }
            let _ = enforce_indexed_global_retention_blocking(
                &root,
                keep_path,
                reserved_bytes,
                reserved_artifacts,
                budget,
            );
        }
        RetentionModeKind::ScanOnly | RetentionModeKind::Disabled => {
            return Ok(run_scan_only_retention_blocking(
                &root,
                directory,
                keep_path,
                reserved_bytes,
                reserved_artifacts,
                budget,
            ));
        }
        RetentionModeKind::Dirty | RetentionModeKind::Reconciling => {}
    }
    Ok(None)
}

fn run_scan_only_retention_blocking(
    root: &Path,
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> Option<RetentionUsage> {
    let thread_scan = enforce_retention_scan_locked_blocking(
        directory,
        keep_path,
        reserved_bytes,
        reserved_artifacts,
        budget,
    );
    if !thread_scan {
        return None;
    }
    enforce_global_retention_scan_locked_blocking(
        root,
        &normalized_retention_path(directory),
        &normalized_retention_path(keep_path),
        reserved_bytes,
        reserved_artifacts,
        budget,
    )
}

fn enforce_retention_scan_locked_blocking(
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> bool {
    let Ok(family_sizes) = logical_artifact_sizes_in_directory(directory) else {
        return false;
    };
    let Ok(mut entries) = std::fs::read_dir(directory) else {
        return false;
    };
    let mut paths = Vec::new();
    let mut total_bytes = 0_u64;
    loop {
        let entry = match entries.next().transpose() {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(_) => return false,
        };
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) == Some("log") {
            let Some(bytes) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| family_sizes.get(stem))
                .copied()
            else {
                return false;
            };
            let Ok(protected) = artifact_is_protected_blocking(&path) else {
                return false;
            };
            if !protected {
                let Some(updated_total) = total_bytes.checked_add(bytes) else {
                    return false;
                };
                total_bytes = updated_total;
            }
            paths.push((path.clone(), bytes, protected));
        }
    }
    paths.sort_unstable_by(|(left, ..), (right, ..)| left.cmp(right));
    budget.listed();

    let mut remove_count = paths
        .iter()
        .filter(|(_, _, protected)| !protected)
        .count()
        .saturating_add(reserved_artifacts)
        .saturating_sub(max_retained_artifacts_per_thread());
    for (path, bytes, protected) in paths {
        if remove_count == 0
            && total_bytes.saturating_add(reserved_bytes) <= MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
        {
            break;
        }
        if path == keep_path || protected {
            continue;
        }
        if budget.spent() {
            budget.thread_backlog = true;
            break;
        }
        budget.attempted += 1;
        let reason = pressure::EvictionReason {
            scope: "thread",
            artifact_count_limit: remove_count > 0,
            logical_storage_byte_limit: total_bytes.saturating_add(reserved_bytes) > MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
        };
        match remove_inactive_output_path_blocking(path, reason, &mut budget.family_inventory) {
            InactiveRemovalOutcome::RemovedOrAbsent => {
                budget.removed += 1;
                remove_count = remove_count.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(bytes);
            }
            InactiveRemovalOutcome::Active => {}
            InactiveRemovalOutcome::Ambiguous(error) => {
                tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact removal remained ambiguous");
                return false;
            }
        }
    }
    true
}


fn enforce_global_retention_scan_locked_blocking(
    tool_output_root: &Path,
    directory: &Path,
    keep_path: &Path,
    reserved_bytes: u64,
    reserved_artifacts: usize,
    budget: &mut EvictionBudget,
) -> Option<RetentionUsage> {
    let Ok(thread_directories) = retention_thread_directories_blocking(tool_output_root) else {
        return None;
    };
    let mut paths = Vec::new();
    let mut usage = RetentionUsage::default();
    let mut observed_thread = false;
    for thread_directory in thread_directories {
        observed_thread |= thread_directory == directory;
        let Ok(family_sizes) = logical_artifact_sizes_in_directory(&thread_directory) else {
            return None;
        };
        let Ok(mut entries) = std::fs::read_dir(&thread_directory) else {
            return None;
        };
        loop {
            let entry = match entries.next().transpose() {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(_) => return None,
            };
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) == Some("log") {
                let Ok(metadata) = entry.metadata() else {
                    return None;
                };
                let bytes = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| family_sizes.get(stem))
                    .copied()?;
                let Ok(modified) = metadata.modified() else {
                    return None;
                };
                let Ok(protected) = artifact_is_protected_blocking(&path) else {
                    return None;
                };
                if !protected {
                    usage.global_bytes = usage.global_bytes.checked_add(bytes)?;
                    if thread_directory == directory {
                        usage.thread_bytes = usage.thread_bytes.checked_add(bytes)?;
                    }
                }
                paths.push((modified, path.clone(), bytes, protected));
            }
        }
    }
    paths.sort_unstable_by(|(left_time, left_path, ..), (right_time, right_path, ..)| {
        left_time
            .cmp(right_time)
            .then_with(|| left_path.cmp(right_path))
    });
    budget.listed();
    let mut remove_count = paths
        .iter()
        .filter(|(_, _, _, protected)| !protected)
        .count()
        .saturating_add(reserved_artifacts)
        .saturating_sub(max_retained_artifacts_total());
    for (_, path, bytes, protected) in paths {
        if remove_count == 0
            && usage.global_bytes.saturating_add(reserved_bytes) <= MAX_RETAINED_ARTIFACT_BYTES_TOTAL
        {
            break;
        }
        if !protected && path != keep_path {
            if budget.spent() {
                budget.global_backlog = true;
                break;
            }
            budget.attempted += 1;
            let reason = pressure::EvictionReason {
                scope: "global",
                artifact_count_limit: remove_count > 0,
                logical_storage_byte_limit: usage.global_bytes.saturating_add(reserved_bytes) > MAX_RETAINED_ARTIFACT_BYTES_TOTAL,
            };
            let same_thread = path.parent() == Some(directory);
            match remove_inactive_output_path_blocking(path, reason, &mut budget.family_inventory) {
                InactiveRemovalOutcome::RemovedOrAbsent => {
                    budget.removed += 1;
                    remove_count = remove_count.saturating_sub(1);
                    usage.global_bytes = usage.global_bytes.saturating_sub(bytes);
                    if same_thread {
                        usage.thread_bytes = usage.thread_bytes.saturating_sub(bytes);
                    }
                }
                InactiveRemovalOutcome::Active => {}
                InactiveRemovalOutcome::Ambiguous(error) => {
                    tracing::debug!(target: "codex_core::tools::command_output_artifact", %error, "artifact removal remained ambiguous");
                    return None;
                }
            }
        }
    }
    // An alias outside the traversed root or a directory which vanished
    // cannot be priced as empty. Leave those cases to the independent lookup.
    observed_thread.then_some(usage)
}

fn retention_usage_locked_blocking(directory: &Path) -> RetentionUsage {
    let root = tool_output_root_for_directory(directory);
    let directory = normalized_retention_path(directory);
    let indexed_usage = {
        let registry = lock_retention_registry();
        registry
            .roots
            .get(&root)
            .and_then(|state| match &state.mode {
                RetentionRootMode::Indexed(index) => Some(RetentionUsage {
                    thread_bytes: index.thread_cache_totals(&directory).0,
                    global_bytes: index.unprotected_bytes,
                }),
                // An unavailable index is not evidence of an exhausted quota.
                // The caller holds the retention permit; scan outside the
                // registry mutex and the shared lock, just as for scan-only
                // roots. Real scan errors still fail closed below.
                RetentionRootMode::Dirty
                | RetentionRootMode::Reconciling { .. }
                | RetentionRootMode::ScanOnly { .. } => None,
            })
    };
    if let Some(usage) = indexed_usage {
        return usage;
    }
    RetentionUsage {
        thread_bytes: log_bytes_in_directory_blocking(&directory, false).unwrap_or(u64::MAX),
        global_bytes: without_shared_retention_lock(&root, || {
            log_bytes_in_tool_output_root_blocking(&root)
        })
        .and_then(Result::ok)
        .unwrap_or(u64::MAX),
    }
}

fn log_bytes_in_directory_blocking(
    directory: &Path,
    include_protected: bool,
) -> std::io::Result<u64> {
    let family_sizes = logical_artifact_sizes_in_directory(directory)?;
    let mut entries = std::fs::read_dir(directory)?;
    let mut bytes = 0_u64;
    while let Some(entry) = entries.next().transpose()? {
        if entry.path().extension().and_then(|value| value.to_str()) == Some("log") {
            if !include_protected && artifact_is_protected_blocking(&entry.path())? {
                continue;
            }
            let path = entry.path();
            let family_bytes = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| family_sizes.get(stem))
                .copied()
                .ok_or_else(|| {
                    std::io::Error::other("artifact family changed during retention scan")
                })?;
            bytes = bytes.checked_add(family_bytes).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "thread artifact byte total overflowed",
                )
            })?;
        }
    }
    Ok(bytes)
}

fn log_bytes_in_tool_output_root_blocking(root: &Path) -> std::io::Result<u64> {
    let mut entries = std::fs::read_dir(root)?;
    let mut bytes = 0_u64;
    while let Some(entry) = entries.next().transpose()? {
        if entry.file_name() != ARTIFACT_RECLAIM_QUARANTINE && entry.metadata()?.is_dir() {
            bytes = bytes
                .checked_add(log_bytes_in_directory_blocking(&entry.path(), false)?)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "global artifact byte total overflowed",
                    )
                })?;
        }
    }
    Ok(bytes)
}

/// This process's admission for a root plus the shared lock, which
/// `held_retention_locks` owns so a full-root pass can release it meanwhile.
struct RetentionSweepPermit {
    root: PathBuf,
    _process_permit: OwnedSemaphorePermit,
}

impl Drop for RetentionSweepPermit {
    fn drop(&mut self) {
        // Release the shared lock before the admission that guards it.
        let lock = held_retention_locks().remove(&self.root);
        drop(lock);
    }
}

/// Shared locks held by this process's retention permits. Admission makes a
/// root's entry exclusive to its one permit holder in this process.
fn held_retention_locks() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, AtomicWriteLock>> {
    static LOCKS: StdMutex<BTreeMap<PathBuf, AtomicWriteLock>> = StdMutex::new(BTreeMap::new());
    LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn retention_shared_lock_held(root: &Path) -> bool {
    held_retention_locks().contains_key(&normalized_tool_output_root(root))
}

/// Runs a full-root pass without the shared lock that this process's permit
/// for `root` holds, then takes the lock back. A scan under that lock queued
/// every other process's artifact commit behind it for seconds. Commits that
/// land meanwhile leave the pass incomplete rather than wrong, and retaking
/// the lock advances the generation, which marks this index stale for them.
/// Discard the pass result if the generation changed or the lock could not be
/// retaken. If reacquisition fails, the holder must not mutate the root.
/// Without a held permit, just runs the pass as before.
fn without_shared_retention_lock<R>(root: &Path, pass: impl FnOnce() -> R) -> Option<R> {
    let root = normalized_tool_output_root(root);
    let released = held_retention_locks().remove(&root);
    let Some(lock) = released else {
        return Some(pass());
    };
    drop(lock);
    let result = pass();
    let lock_target = retention_interprocess_lock_target(&root);
    match acquire_atomic_write_lock(&lock_target).and_then(|lock| {
        advance_retention_interprocess_generation(&root, &lock_target, None)
            .map(|generation_changed| (lock, generation_changed))
    }) {
        Ok((lock, generation_changed)) => {
            held_retention_locks().insert(root, lock);
            (!generation_changed).then_some(result)
        }
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            None
        }
    }
}

fn record_retention_sweep_permit_failure(root: &Path, error: &dyn fmt::Display) {
    tracing::warn!(target: "codex_core::tools::command_output_artifact",
        root = %root.display(),
        %error,
        "skipping artifact retention bookkeeping because its shared lock is unavailable"
    );
}

#[derive(Default)]
struct RetentionInterprocessRootState {
    generation: Option<u64>,
    index_stale: bool,
}

fn retention_interprocess_lock_target(root: &Path) -> PathBuf {
    let normalized_root = normalized_tool_output_root(root);
    let identity = hex::encode(Sha256::digest(normalized_root.to_string_lossy().as_bytes()));
    std::env::temp_dir().join(format!("openai-codex-tool-output-retention-v2-{identity}"))
}

fn retention_interprocess_states()
-> &'static StdMutex<BTreeMap<PathBuf, RetentionInterprocessRootState>> {
    static STATES: OnceLock<StdMutex<BTreeMap<PathBuf, RetentionInterprocessRootState>>> =
        OnceLock::new();
    STATES.get_or_init(|| StdMutex::new(BTreeMap::new()))
}

fn take_retention_interprocess_index_stale(root: &Path) -> bool {
    let root = normalized_tool_output_root(root);
    let mut states = retention_interprocess_states()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let state = states
        .entry(root)
        .or_insert_with(|| RetentionInterprocessRootState {
            generation: None,
            index_stale: true,
        });
    std::mem::take(&mut state.index_stale)
}

fn mark_retention_interprocess_index_stale(root: &Path) {
    let root = normalized_tool_output_root(root);
    if let Some(state) = retention_interprocess_states()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_mut(&root)
    {
        state.index_stale = true;
    }
}

fn advance_retention_interprocess_generation(
    root: &Path,
    lock_target: &Path,
    deadline: Option<tokio::time::Instant>,
) -> std::io::Result<bool> {
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    let (previous, next, recovered) = match std::fs::read_to_string(lock_target) {
        Ok(value) => match value
            .trim()
            .parse::<u64>()
            .ok()
            .and_then(|previous| previous.checked_add(1).map(|next| (previous, next)))
        {
            Some((previous, next)) => (previous, next, false),
            None => (0, 1, true),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (0, 1, false),
        Err(err) => return Err(err),
    };
    // This counter invalidates in-memory indexes in other live processes; it
    // is not artifact recovery data. Atomic replacement under the existing OS
    // lock is required, but syncing it on every admission buys no durability:
    // after a machine restart every process rebuilds its index from disk.
    let parent = lock_target.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "retention generation has no parent",
        )
    })?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(next.to_string().as_bytes())?;
    let (_file, temporary_path) = temporary.keep().map_err(|error| error.error)?;
    let temporary_path = tempfile::TempPath::try_from_path(temporary_path)?;
    // Check at publication too: preparing the next generation can block even
    // after the lease has been acquired. Once rename starts, finish under custody.
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    std::fs::rename(&temporary_path, lock_target)?;
    let root = normalized_tool_output_root(root);
    let mut states = retention_interprocess_states()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let state = retention_interprocess_state(&mut states, root);
    // Report this advance's observation separately from an older stale flag
    // retained for a deliberately deferred background scan.
    let generation_changed =
        recovered || state.generation.is_none_or(|observed| observed != previous);
    if generation_changed {
        state.index_stale = true;
    }
    state.generation = Some(next);
    Ok(generation_changed)
}

/// Records the shared generation that a scan without the shared lock starts
/// from. The lock is held only to read it, so no commit is mid-flight, and the
/// generation is left unchanged, so other processes keep their indexes. Any
/// later permit, in any process, advances past it.
fn observe_retention_interprocess_generation(root: &Path) -> std::io::Result<()> {
    let lock_target = retention_interprocess_lock_target(root);
    let _lock = acquire_atomic_write_lock(&lock_target)?;
    let observed = match std::fs::read_to_string(&lock_target) {
        Ok(value) => value.trim().parse::<u64>().ok(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(err) => return Err(err),
    };
    let root = normalized_tool_output_root(root);
    let mut states = retention_interprocess_states()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let state = retention_interprocess_state(&mut states, root);
    // A malformed generation stays stale until the next permit repairs it.
    state.index_stale = observed.is_none();
    state.generation = observed;
    Ok(())
}

fn retention_interprocess_state(
    states: &mut BTreeMap<PathBuf, RetentionInterprocessRootState>,
    root: PathBuf,
) -> &mut RetentionInterprocessRootState {
    if !states.contains_key(&root)
        && states.len() >= MAX_RETENTION_INDEX_ROOTS
        && let Some(evicted) = states.keys().next().cloned()
    {
        states.remove(&evicted);
    }
    states
        .entry(root)
        .or_insert_with(|| RetentionInterprocessRootState {
            generation: None,
            index_stale: true,
        })
}

/// This process's retention admission, without the shared lock.
async fn retention_process_admission(root: &Path) -> Option<(PathBuf, OwnedSemaphorePermit)> {
    let (root, semaphore) = match retention_sweep_admission(root).await {
        Ok(admission) => admission,
        Err(error) => {
            record_retention_sweep_permit_failure(root, &error);
            return None;
        }
    };
    match semaphore.acquire_owned().await {
        Ok(permit) => Some((root, permit)),
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            None
        }
    }
}

async fn retention_sweep_permit(root: &Path) -> Option<RetentionSweepPermit> {
    let (root, process_permit) = retention_process_admission(root).await?;
    let lock_root = root.clone();
    match tokio::task::spawn_blocking(move || {
        retention_sweep_permit_blocking(&lock_root, process_permit)
    })
    .await
    {
        Ok(Ok(permit)) => Some(permit),
        Ok(Err(error)) => {
            record_retention_sweep_permit_failure(&root, &error);
            None
        }
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            None
        }
    }
}

fn retention_sweep_permit_blocking(
    root: &Path,
    process_permit: OwnedSemaphorePermit,
) -> std::io::Result<RetentionSweepPermit> {
    retention_sweep_permit_blocking_with_deadline(root, process_permit, None)
}

fn retention_sweep_permit_blocking_with_deadline(
    root: &Path,
    process_permit: OwnedSemaphorePermit,
    deadline: Option<tokio::time::Instant>,
) -> std::io::Result<RetentionSweepPermit> {
    // The OS lock acquisition can outlive its awaiter. Move admission into this
    // worker before the first filesystem wait, including on error and panic.
    if let Some(deadline) = deadline {
        remaining_admission_time(deadline)?;
    }
    let lock_target = retention_interprocess_lock_target(root);
    let interprocess_lock = if let Some(deadline) = deadline {
        loop {
            remaining_admission_time(deadline)?;
            if let Some(lock) = codex_file_system::try_acquire_atomic_write_lock(&lock_target)? {
                break lock;
            }
            std::thread::sleep(
                remaining_admission_time(deadline)?.min(std::time::Duration::from_millis(50)),
            );
        }
    } else {
        acquire_atomic_write_lock(&lock_target)?
    };
    advance_retention_interprocess_generation(root, &lock_target, deadline)?;
    let root = normalized_tool_output_root(root);
    held_retention_locks().insert(root.clone(), interprocess_lock);
    Ok(RetentionSweepPermit {
        root,
        _process_permit: process_permit,
    })
}

async fn retention_sweep_permit_for_directory(directory: &Path) -> Option<RetentionSweepPermit> {
    retention_sweep_permit(directory.parent().unwrap_or_else(|| Path::new("."))).await
}



async fn retention_sweep_admission(
    root: &Path,
) -> Result<(PathBuf, Arc<Semaphore>), tokio::task::JoinError> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let root = normalized_tool_output_root(&root);
        let semaphore = retention_sweep_semaphore(&root);
        (root, semaphore)
    })
    .await
}

async fn retention_sweep_admission_for_directory(
    directory: &Path,
) -> Result<(PathBuf, Arc<Semaphore>), tokio::task::JoinError> {
    retention_sweep_admission(directory.parent().unwrap_or_else(|| Path::new("."))).await
}

static RETENTION_SWEEP_SEMAPHORES: StdMutex<BTreeMap<PathBuf, Weak<Semaphore>>> =
    StdMutex::new(BTreeMap::new());

fn retention_sweep_semaphore(root: &Path) -> Arc<Semaphore> {
    let root = normalized_tool_output_root(root);
    let mut semaphores = RETENTION_SWEEP_SEMAPHORES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    semaphores.retain(|_, semaphore| semaphore.strong_count() > 0);
    if let Some(semaphore) = semaphores.get(&root).and_then(Weak::upgrade) {
        return semaphore;
    }
    let semaphore = Arc::new(Semaphore::new(1));
    semaphores.insert(root, Arc::downgrade(&semaphore));
    semaphore
}











fn remove_inactive_output_path_blocking(
    path: PathBuf,
    reason: pressure::EvictionReason,
    inventory: &mut EvictionFamilyInventory,
) -> InactiveRemovalOutcome {
    // Release completed recovery residency before the existing writer/retention
    // admission probes; otherwise a cache lease would look like active work.
    #[cfg(windows)]
    let _cache_mutation = immutable_snapshot_cache::shared().mutating(&path);
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return InactiveRemovalOutcome::RemovedOrAbsent;
        }
        Err(err) => return InactiveRemovalOutcome::Ambiguous(err),
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return InactiveRemovalOutcome::Active;
        }
        Err(err) => return InactiveRemovalOutcome::Ambiguous(err.into()),
    }
    // A cached retention index can predate another process's protection marker.
    // Recheck under the existing retention and writer locks before deleting any
    // family member. Treat a stale index as ambiguous so its obsolete byte/count
    // totals cannot drive eviction of unrelated artifacts either.
    match artifact_is_protected_blocking(&path) {
        Ok(false) => {}
        Ok(true) => {
            return InactiveRemovalOutcome::Ambiguous(std::io::Error::other(
                "artifact acquired tool-history protection after retention indexing",
            ));
        }
        Err(err) => return InactiveRemovalOutcome::Ambiguous(err),
    }
    let members = match inventory.take(&path) {
        Ok(members) => members,
        Err(error) => {
            pressure::record_eviction(&path, reason, serde_json::json!({
                "status":"unknown", "error":error.to_string()
            }), false);
            return InactiveRemovalOutcome::Ambiguous(error);
        }
    };
    let before = pressure::before_eviction(&path, &members);
    let removal = remove_listed_logical_artifact_files(&path, &members);
    let removed = removal.is_ok()
        || removal.as_ref().is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    pressure::record_eviction(&path, reason, before, removed);
    match removal {
        Ok(()) => InactiveRemovalOutcome::RemovedOrAbsent,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            InactiveRemovalOutcome::RemovedOrAbsent
        }
        Err(err) => InactiveRemovalOutcome::Ambiguous(err),
    }
}

// One directory pass accounts for every segment and sidecar. Scan-only roots
// must not rescan the directory once per artifact (quadratic in family count).
fn logical_artifact_sizes_in_directory(directory: &Path) -> std::io::Result<BTreeMap<String, u64>> {
    let mut sizes = BTreeMap::<String, u64>::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(logical_artifact_stem) else {
            continue;
        };
        let bytes = sizes.entry(stem.to_string()).or_default();
        *bytes = bytes.checked_add(entry.metadata()?.len()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "logical artifact byte total overflowed",
            )
        })?;
    }
    Ok(sizes)
}

fn logical_artifact_disk_bytes(path: &Path) -> std::io::Result<u64> {
    let Some(directory) = path.parent() else {
        return Ok(0);
    };
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let mut bytes = 0_u64;
    let base_name = format!("{stem}.log");
    let metadata_name = format!("{stem}.meta.json");
    let segment_prefix = format!("{stem}.segment-");
    let counted = |name: &std::ffi::OsStr| {
        let name = name.to_string_lossy();
        name == base_name || name == metadata_name || name.starts_with(segment_prefix.as_str())
    };
    let mut charge = |len| -> std::io::Result<()> {
        bytes = bytes.checked_add(len).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "logical artifact byte total overflowed")
        })?;
        Ok(())
    };
    #[cfg(windows)]
    if visit_windows_artifact_family(directory, stem, |name, len| {
        if counted(name) { charge(len)?; }
        Ok(())
    })? {
        return Ok(bytes);
    }
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if counted(&entry.file_name()) {
            charge(entry.metadata()?.len())?;
        }
    }
    Ok(bytes)
}

