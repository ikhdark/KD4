//! Retained tool artifacts and bounded selectors. Callers retain authorization and delivery policy.
#![deny(clippy::print_stdout, clippy::print_stderr)]
mod command_log_read;
pub mod exact_reuse;
mod generated_images;
mod producer_selection;
mod regex_candidates;
mod thread_reclaim;
pub use generated_images::image_generation_artifact_path;
pub use producer_selection::select_current_file_snapshot;
pub use producer_selection::select_file_snapshot_for_script;
pub use producer_selection::select_file_snapshot_with_ceiling;
pub use producer_selection::select_producer_snapshot;
pub use thread_reclaim::spawn_unresumable_thread_artifact_reclaim;
pub mod recovery;
pub mod source;
pub mod capture;
pub mod comparison;
pub mod line_mapping;
pub mod structured;
pub mod structured_query;
pub mod pressure;

#[cfg(windows)]
mod immutable_snapshot_cache;

mod artifact_family;
mod canonical;
mod durable_receipts;
mod history_protection;
mod history_remint;
mod json_pointers;
mod logical_transaction;
mod raw_output;
mod raw_write;
mod retention;
mod rollout_durability;
mod selector;
mod snapshot;
mod status;

pub use status::{
    ArtifactAccess, ArtifactAccessReason, HistoricalAuthenticity, RetentionLimitReason,
    RetentionObservation, RetrievalAvailability, SelectionStatus,
};

pub use canonical::attach::attach_canonical_output_artifact;
pub use canonical::create::{
    create_canonical_output_artifact, create_canonical_output_artifact_with_id,
    create_source_snapshot_artifact_with_completion, create_tool_history_output_artifact,
};
pub use canonical::retention::{PendingCanonicalRetention, reserve_canonical_retention};
pub use durable_receipts::{
    DurableReceiptLoadError, create_durable_receipt_artifact, create_durable_recovery_artifact,
    load_durable_receipt, load_durable_receipt_checked,
    release_unpublished_durable_receipt_artifact,
};
pub use history_protection::{
    created_source_snapshot_is_protected, protect_retrievable_tool_history_artifacts,
    prune_active_tool_history_artifact_protection,
    reconcile_active_tool_history_artifact_protection,
};
pub use history_remint::remint_tool_history_artifact_for_thread;
pub use json_pointers::raw_json_pointer_index;
pub use raw_output::{CommandLogCeilingGap, RawOutputArtifact};
pub use raw_write::{create_raw_output_artifact, replace_raw_output_artifact};
pub use rollout_durability::{
    acquire_artifact_residency, artifact_residency_file, retain_external_rollout_ownership,
    sync_tool_output_artifacts,
};
pub use selector::{
    ByteSubdivisionPlan, ReadToolOutputResult, ToolOutputSelector, ToolOutputSelectorResult,
    ToolOutputSelectorStatus,
};
pub use selector::ranges::{normalize_byte_ranges_with_fit, normalize_line_ranges};
pub use snapshot::{
    RetainedCommandOutputPage, audit_tool_output_reference, find_other_thread_artifact_owner,
    load_tool_output_snapshot, load_tool_output_snapshot_cancellable,
    read_complete_canonical_snapshot, read_retained_command_output_page,
    read_tool_output_selectors_with_ceiling_and_reuse,
};
pub use snapshot::selection::bounded_page_selectors;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;

use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalJsonPointer;
use codex_tools::CanonicalToolResultKind;
use codex_tools::ToolProjectionSection;
use serde::Deserialize;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::exact_reuse::ExactResultCache;
use crate::exact_reuse::ExactReuseKey;
use artifact_family::logical_artifact_stem;
use canonical::metadata::canonical_line_starts;
pub(crate) use history_protection::protect_active_tool_history_artifacts;
use json_pointers::ValidatedJsonPointers;
pub(crate) use retention::index::{RetentionModeKind, max_retained_artifacts_per_thread};
use retention::index::{
    RetentionRootState, normalized_retention_path, transition_current_root_to_dirty,
};
use retention::locks::{
    record_retention_sweep_permit_failure, retention_process_admission,
    retention_sweep_permit_blocking_with_deadline,
};
use rollout_durability::{defer_artifact_sync, retire_pending_artifact_sync};
use selector::exact::{
    exact_script_fragment_price, exact_selector_result, oversized_json_selection,
    too_large_result,
};
use selector::pricing::{
    SelectorPartCost, SelectorResponseCost, largest_fitting_byte_prefix,
    response_fits_recovery_token_ceiling, successful_byte_selector_result,
};
use selector::ranges::{invalid_selector_result, normalize_tool_output_selectors_with_fit};
use selector::search::{
    CommandSearchSnapshot, SearchBudget, mark_missing_search_context, search_argument_error,
    search_logical_artifact,
};
use snapshot::authentication::SnapshotReadLimit;
use snapshot::load_tool_output_snapshot_with_limit;
use snapshot::selection::{recovery_source_charge, select_tool_output_snapshot};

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
/// Per-command ceiling for a plain command log (user decision, 2026-11-15).
/// Below it every producer byte is kept; past it nothing is appended and the
/// omitted byte count is recorded as an explicit gap.
pub const MAX_COMMAND_LOG_BYTES: u64 = 1024 * 1024 * 1024;
const COMMAND_LOG_CEILING_RECOVERY_HINT: &str = "Bytes after the per-command log ceiling were not captured and cannot be recovered from this artifact. Read the retained prefix with read_tool_output. Do not repeat the same command to see later output; run a narrower one (filter, limit, or write to a file) only if it is read-only or safely repeatable.";
pub const LAZY_RAW_OUTPUT_ARTIFACT_THRESHOLD_BYTES: usize = 64 * 1024;
const STREAMING_ARTIFACT_BUFFER_BYTES: usize = 64 * 1024;
const ARTIFACT_RECLAIM_QUARANTINE: &str = ".reclaimed-thread-artifacts";
const MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD: u64 = 256 * 1024 * 1024;
// Both byte budgets apply to evictable cache bytes, like the artifact-count
// limits. Durable protected history must not exhaust admission for its own
// thread's recovery directory or for other resumable threads.
const MAX_RETAINED_ARTIFACT_BYTES_TOTAL: u64 = 2 * 1024 * 1024 * 1024;
const MAX_RETENTION_INDEX_ROOTS: usize = 4;
// A commit phase at least this long is logged with its name, so a held tool
// result can be attributed to admission, the shared lock, or bookkeeping.
const SLOW_ARTIFACT_COMMIT_PHASE: std::time::Duration = std::time::Duration::from_millis(250);
pub const RECOVERY_AGGREGATE_TOKEN_CEILING: usize = 10_000;
const RECOVERY_FRAGMENT_TOKEN_CEILING: usize = 1_000;
pub const RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN: usize = 128;
pub(crate) const ARTIFACT_SEARCH_DEFAULT_MAX_RESULTS: usize = 20;
pub const ARTIFACT_SEARCH_MAX_RESULTS: usize = 100;
pub const ARTIFACT_SEARCH_MAX_CONTEXT_LINES: usize = 20;
pub const ARTIFACT_SEARCH_MAX_QUERY_BYTES: usize = 1_024;
pub const ARTIFACT_REGEX_MAX_SEARCH_BYTES: usize = 1024 * 1024;
pub const ARTIFACT_TAIL_DEFAULT_LINES: usize = 200;
pub const ARTIFACT_TAIL_MAX_LINES: usize = 2_000;
pub const ARTIFACT_TAIL_DEFAULT_BYTES: usize = 16_384;
pub const ARTIFACT_TAIL_MAX_BYTES: usize = 1024 * 1024;
const LOGICAL_ARTIFACT_METADATA_VERSION: u8 = 1;


const LOGICAL_ARTIFACT_TRANSACTION_EXTENSION: &str = "transaction";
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

impl LogicalArtifactMetadata {
    // The loader validates the logical format version. Version zero is the
    // legacy raw observation with no producer-time authentication.
    fn authenticity(&self) -> HistoricalAuthenticity {
        if self.version == 0 {
            HistoricalAuthenticity::Unverified
        } else {
            HistoricalAuthenticity::Authenticated
        }
    }

    // Coverage alone does not authenticate a snapshot or bind a caller's expected length.
    fn coverage_complete(&self) -> bool {
        self.capture_complete && self.complete && self.unavailable_ranges.is_empty()
    }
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

#[derive(Debug, Default)]
struct RetentionRegistry {
    roots: BTreeMap<PathBuf, RetentionRootState>,
    access_clock: u64,
    pending_sync: BTreeMap<PathBuf, BTreeMap<PathBuf, u64>>,
    next_sync: u64,
    evictions: std::collections::VecDeque<pressure::EvictionReceipt>,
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

    // FromStr also accepts alternate UUID spellings. Public handles used as
    // storage keys must match the exact spelling issued by the owner.
    fn parse_canonical(value: &str) -> Option<Self> {
        value.parse::<Self>().ok().filter(|id| id.to_string() == value)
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

const ARTIFACT_LOG_TARGET: &str = module_path!();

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
    fn read_failed(err: impl fmt::Display) -> Self {
        Self::Io(format!("failed to read artifact: {err}"))
    }

    fn inspect_failed(err: std::io::Error) -> Self {
        Self::Io(format!("failed to inspect artifact: {err}"))
    }

    fn invalid_line_index() -> Self {
        Self::Corrupt("artifact line index does not match its validated snapshot".into())
    }

    pub fn for_model(&self) -> String {
        match self {
            Self::InvalidArtifactId => "artifact_id must be a UUID".to_string(),
            Self::InvalidRange(message) | Self::Io(message) | Self::Corrupt(message) => message.clone(),
            Self::Expired => ARTIFACT_EXPIRED_MESSAGE.to_string(),
            Self::StillWriting => ARTIFACT_WRITING_MESSAGE.to_string(),
            // The descendant hint uses the same live-subtree relation that
            // admits `source_thread_id`; that call re-verifies it.
            Self::OwnedByOtherThread { owner_thread_id, known_descendant } => {
                let message = |relation: &str, recovery: fmt::Arguments<'_>| {
                    format!(
                        "artifact handle was found in another thread ({owner_thread_id}{relation}), not this one; this ownership hint does not authenticate its bytes or retention. \
                         {recovery} \
                         Do not replay its producer."
                    )
                };
                if *known_descendant {
                    message(", a descendant agent of this thread", format_args!(
                        "To recover it, call read_tool_output again with source_thread_id \"{owner_thread_id}\" and the same artifact_id and selectors; that call re-verifies the descendant lineage. \
                         Output already in context remains usable."
                    ))
                } else {
                    message("", format_args!(
                        "For a verified descendant, use read_tool_output with source_thread_id; \
                         otherwise ask the owner for the needed evidence; output already in context remains usable."
                    ))
                }
            }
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

mod selective_json;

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

fn open_regular_artifact(path: &Path) -> Result<(File, u64), ReadToolOutputError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    configure_no_follow_open(&mut options);
    let file = options.open(path).map_err(map_artifact_open_error)?;
    let metadata = file.metadata().map_err(ReadToolOutputError::inspect_failed)?;
    if !metadata.is_file() || metadata_is_reparse_point(&metadata) {
        return Err(ReadToolOutputError::Expired);
    }
    Ok((file, metadata.len()))
}

fn retained_byte_range_message(retained_bytes: u64) -> String {
    format!("byte range must be within retained bytes 0..{retained_bytes}")
}

fn artifact_creation_error(path: &Path, err: std::io::Error) -> String {
    format!("failed to create `{}`: {err}", path.display())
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
