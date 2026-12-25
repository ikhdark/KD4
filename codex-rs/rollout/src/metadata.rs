//! Finds the index row a rollout answers to: expected_thread_metadata_for_rollout.

use crate::compression;
use crate::list::parse_timestamp_uuid_from_filename;
use codex_protocol::ThreadId;
use codex_utils_absolute_path::normalize_for_native_workdir;
use std::path::Path;

mod backfill;
mod projection;
mod read_stop;
mod row_builder;
mod scan;
mod source_fence;

pub(crate) use backfill::backfill_sessions_until;
pub use crate::metadata::row_builder::builder_from_items;
pub(crate) use scan::extract_metadata_from_rollout;
pub use scan::has_unavailable_session_meta;
pub(crate) use backfill::BACKFILL_LEASE_SECONDS;
pub(crate) use crate::metadata::backfill::memo::BackfillMemo;
pub(crate) use crate::metadata::backfill::memo::PassRemainder;
pub(crate) use projection::RolloutMetadataAccumulator;
pub(crate) use read_stop::BackfillReadScope;
pub(crate) use read_stop::BackfillReadStop;
pub(crate) use read_stop::BackfillReader;
pub(crate) use source_fence::prepare_request_source_fence;
pub(crate) use source_fence::rollout_source_version;
use crate::metadata::backfill::discovery::BackfillDiscovery;
use crate::metadata::backfill::lease_heartbeat::BackfillHeartbeat;
use crate::metadata::backfill::memo::BackfillMemoEntry;
use crate::metadata::backfill::memo::BackfillMemoOutcome;
use crate::metadata::backfill::memo::BackfillMemoStatus;
use crate::metadata::backfill::memo::apply_backfill_memo_updates;
use crate::metadata::backfill::rollout_read::BackfillRead;
use crate::metadata::backfill::rollout_read::finish_backfill_read;
use crate::metadata::backfill::rollout_read::start_backfill_read;
use projection::file_modified_time_utc;
use source_fence::backfill_source_version;
use source_fence::prepare_reconciliation_source_fence;

const LOG_TARGET: &str = module_path!();

/// Pre-extraction authority snapshot for a rollout. The index lookup matches
/// the stored path spelling exactly, while reconciliation compares locations
/// as paths. A row indexed under another safe spelling of this same file (such
/// as a Windows verbatim prefix) is its existing authority, not a concurrent insert.
pub(crate) async fn expected_thread_metadata_for_rollout(
    runtime: &codex_state::StateRuntime,
    rollout_path: &Path,
) -> anyhow::Result<Option<codex_state::ThreadMetadata>> {
    if let Some(metadata) = runtime
        .thread_metadata_for_rollout_path(rollout_path)
        .await?
    {
        return Ok(Some(metadata));
    }
    let plain_rollout_path = compression::plain_rollout_path(rollout_path);
    let Some((_, uuid)) = plain_rollout_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_timestamp_uuid_from_filename)
    else {
        return Ok(None);
    };
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = normalize_for_native_workdir(&plain_rollout_path);
    Ok(runtime.get_thread(thread_id).await?.filter(|metadata| {
        // Compare the logical rollout path under the platform's safe spelling
        // rules, without accepting a genuinely moved rollout.
        let plain_stored_path = compression::plain_rollout_path(&metadata.rollout_path);
        normalize_for_native_workdir(&plain_stored_path) == rollout_path
    }))
}
