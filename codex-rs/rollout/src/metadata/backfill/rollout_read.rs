//! Owns one rollout's independent read within a pass.

use codex_state::ExtractionOutcome;

use crate::metadata::backfill::discovery::BackfillRolloutPath;
use crate::metadata::backfill::memo::BackfillMemo;
use crate::metadata::backfill::memo::BackfillMemoStatus;
use crate::metadata::expected_thread_metadata_for_rollout;
use crate::metadata::read_stop::BackfillReadStop;
use crate::metadata::scan::extract_metadata_inner;
use crate::metadata::source_fence::RolloutSourceVersion;
use crate::metadata::source_fence::backfill_source_version;
use crate::payload_artifact::PayloadDependencyVersion;

/// One rollout's independent read work within a backfill pass.
pub(in crate::metadata) enum BackfillRead {
    SourceUnavailable,
    AuthorityUnavailable,
    Unchanged {
        source_version: RolloutSourceVersion,
        status: BackfillMemoStatus,
    },
    Read {
        start: Box<BackfillReadStart>,
        extraction: anyhow::Result<Box<ExtractionOutcome>>,
    },
}

/// A rollout's stamps and row snapshot, taken before its history is read.
pub(in crate::metadata) struct BackfillReadStart {
    pub(super) source_version: RolloutSourceVersion,
    pub(super) gap_dependencies: Option<Vec<PayloadDependencyVersion>>,
    pub(super) expected: Option<codex_state::ThreadMetadata>,
}

/// Everything a read needs from the database, awaited on the pass's own task. An in-flight read
/// advances only while the pass polls it, so one waiting on a pooled connection would keep it
/// through the pass's writes: enough of them exhaust the pool, the pass cannot write, and every
/// state DB user waits out the pool's acquire timeout.
pub(in crate::metadata) async fn start_backfill_read(
    runtime: &codex_state::StateRuntime,
    rollout: &BackfillRolloutPath,
    memo: &BackfillMemo,
    stop: &BackfillReadStop,
) -> Result<BackfillReadStart, BackfillRead> {
    let Ok(source_version) = backfill_source_version(&rollout.path).await else {
        return Err(BackfillRead::SourceUnavailable);
    };
    let Ok(expected) = expected_thread_metadata_for_rollout(runtime, &rollout.path).await else {
        return Err(BackfillRead::AuthorityUnavailable);
    };
    if let Some(status) = memo.reusable_outcome(&rollout.path, &source_version).await
        && (status != BackfillMemoStatus::Settled || expected.is_some())
    {
        return Err(BackfillRead::Unchanged {
            source_version,
            status,
        });
    }
    // Stamp a known gap's payloads before reading it again, so a payload that
    // appears during or after this read is still a change for the next pass.
    let gap_dependencies = if memo.payload_gap_at(&rollout.path, &source_version) {
        crate::payload_artifact::named_payload_versions_for_backfill(
            &source_version.state_version.0,
            stop.clone(),
        )
        .await
        .ok()
    } else {
        None
    };
    Ok(BackfillReadStart {
        source_version,
        gap_dependencies,
        expected,
    })
}

pub(in crate::metadata) async fn finish_backfill_read(
    start: Result<BackfillReadStart, BackfillRead>,
    rollout: &BackfillRolloutPath,
    stop: BackfillReadStop,
) -> BackfillRead {
    let start = match start {
        Ok(start) => start,
        Err(read) => return read,
    };
    let extraction = extract_metadata_inner(&rollout.path, Some(stop)).await;
    BackfillRead::Read {
        start: Box::new(start),
        extraction: extraction.map(Box::new),
    }
}
