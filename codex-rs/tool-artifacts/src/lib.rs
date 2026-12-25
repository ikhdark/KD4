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
mod recovery_recipe;
mod retention;
mod rollout_durability;
mod selector;
mod snapshot;
mod status;
mod artifact_id;
mod directory_sync;
mod logical_metadata;
mod protection_marker;
mod read_error;
mod regular_file;
mod residency;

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
    load_durable_receipt_checked,
    release_unpublished_durable_receipt_artifact,
};
pub use history_protection::{
    created_source_snapshot_is_protected, protect_retrievable_tool_history_artifacts,
    prune_active_tool_history_artifact_protection,
};
pub use history_remint::remint_tool_history_artifact_for_thread;
pub use json_pointers::raw_json_pointer_index;
pub use raw_output::{CommandLogCeilingGap, RawOutputArtifact};
pub use raw_write::{create_raw_output_artifact, replace_raw_output_artifact};
pub use recovery_recipe::READ_TOOL_OUTPUT_TOOL_NAME;
pub use recovery_recipe::byte_recovery_recipe;
pub use recovery_recipe::command_log_recovery_recipe;
pub use recovery_recipe::pointer_recovery_recipe;
pub use recovery_recipe::recovery_recipe;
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
pub use snapshot::page_window::bounded_page_selectors;

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalJsonPointer;

use artifact_family::logical_artifact_stem;
use canonical::metadata::canonical_line_starts;
use json_pointers::ValidatedJsonPointers;
pub(crate) use retention::index::{RetentionModeKind, max_retained_artifacts_per_thread};
use retention::index::{
    normalized_retention_path, transition_current_root_to_dirty,
};
use retention::locks::{
    record_retention_sweep_permit_failure, retention_process_admission,
    retention_sweep_permit_blocking_with_deadline,
};
use rollout_durability::{defer_artifact_sync, retire_pending_artifact_sync};
use selector::exact::{
    exact_script_fragment_price, exact_selector_result, oversized_json_selection,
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
pub use artifact_id::ToolOutputArtifactId;
pub use canonical::CanonicalOutputArtifact;
pub use history_protection::protect_active_tool_history_artifact;
pub use raw_output::MAX_COMMAND_LOG_BYTES;
pub use read_error::DESCENDANT_RECHECKED;
pub use read_error::DO_NOT_REPLAY;
pub use read_error::OWNERSHIP_CAVEAT;
pub use read_error::PRIOR_OUTPUT;
pub use read_error::ReadToolOutputError;
pub use snapshot::ToolOutputSnapshot;
use crate::retention::index::MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD;
use crate::retention::index::MAX_RETAINED_ARTIFACT_BYTES_TOTAL;
use crate::retention::registry::MAX_RETENTION_INDEX_ROOTS;
use crate::retention::registry::RetentionRegistry;
use crate::retention::registry::lock_retention_registry;
use crate::retention::slow_commit::record_slow_artifact_commit_phase;
use crate::selector::ranges::retained_byte_range_message;
use directory_sync::sync_directory;
use directory_sync::sync_parent_directory;
use json_pointers::RawJsonPointerIndex;
use logical_metadata::LOGICAL_ARTIFACT_METADATA_VERSION;
use logical_metadata::LOGICAL_ARTIFACT_TRANSACTION_EXTENSION;
use logical_metadata::LogicalArtifactMetadata;
use logical_metadata::LogicalArtifactSegment;
use logical_metadata::logical_metadata_path;
use logical_metadata::logical_segment_path;
use logical_metadata::logical_transaction_path;
use protection_marker::ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION;
use protection_marker::ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES;
use protection_marker::ArtifactProtection;
use protection_marker::DURABLE_RECEIPT_PROTECTION_EXTENSION;
use protection_marker::DURABLE_RECEIPT_PROTECTION_MARKER_BYTES;
use raw_output::COMMAND_LOG_CEILING_RECOVERY_HINT;
use raw_write::RawCaptureMetadata;
use raw_write::artifact_creation_error;
use regular_file::configure_no_follow_open;
use regular_file::metadata_is_reparse_point;
use regular_file::open_regular_artifact;
use selector::RECOVERY_SELECTION_CANCELLED;
use selector::check_selection_cancelled;
use selector::selection_cancelled;
use thread_reclaim::ARTIFACT_RECLAIM_QUARANTINE;

pub(crate) const MAX_RAW_OUTPUT_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
pub const LAZY_RAW_OUTPUT_ARTIFACT_THRESHOLD_BYTES: usize = 64 * 1024;
const STREAMING_ARTIFACT_BUFFER_BYTES: usize = 64 * 1024;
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

mod selective_json;

async fn run_blocking_artifact_io<T, F>(operation: F) -> std::io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> std::io::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(std::io::Error::other)?
}
