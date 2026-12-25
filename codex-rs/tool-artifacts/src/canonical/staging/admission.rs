//! Owns the in-process limits on concurrent artifact staging.

use std::sync::Arc;
use std::sync::OnceLock;

use codex_tools::CanonicalToolResult;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use crate::MAX_RAW_OUTPUT_ARTIFACT_BYTES;
use crate::canonical::metadata::MAX_CANONICAL_LINE_OFFSETS;
use crate::canonical::metadata::MAX_CANONICAL_METADATA_BYTES;
use crate::canonical::metadata::canonical_invariant_metadata_bytes;
use crate::canonical::metadata::canonical_staged_len;

const ARTIFACT_STAGE_WORKERS: usize = 4;

const ARTIFACT_STAGE_BYTE_CAPACITY: u32 = 1024 * 1024 * 1024;

// Well inside the default nested tool timeout; staging itself is short.
pub(crate) const ARTIFACT_STAGE_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

pub(in crate::canonical) type StageAdmission = (OwnedSemaphorePermit, OwnedSemaphorePermit);

// Separate from retention admission: slow staging does not hold the global
// retention lock. Reserve both worker count and body/metadata workspace before cloning.
pub(crate) async fn admit_artifact_stage(
    canonical: &CanonicalToolResult,
    deadline: tokio::time::Instant,
) -> Result<StageAdmission, String> {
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
) -> Result<StageAdmission, String> {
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
