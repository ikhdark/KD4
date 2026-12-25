//! Prepare immutable commit data and coordinate bounded retention admission.
pub(super) mod attach;
pub(super) mod create;
pub(super) mod metadata;
pub(super) mod retention;
mod shared_backing;
pub(super) mod staging;

use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalToolResult;
use sha2::Digest;
use sha2::Sha256;
use tokio::sync::OwnedSemaphorePermit;

use crate::LOGICAL_ARTIFACT_METADATA_VERSION;
use crate::LogicalArtifactMetadata;
use crate::LogicalArtifactSegment;
use crate::MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD;
use crate::MAX_RETAINED_ARTIFACT_BYTES_TOTAL;
use crate::ToolOutputArtifactId;
use crate::record_slow_artifact_commit_phase;
use crate::canonical::metadata::{CanonicalMetadataBudget, normalized_unavailable_ranges};
use crate::canonical::staging::{
    ARTIFACT_STAGE_ADMISSION_WAIT, NativeStageSlot, StageAdmission, StageOwner, StagedLogicalSegment,
    acquire_native_stage_slot_blocking, retained_staged_segment, stage_logical_segments_blocking,
};
use crate::logical_transaction::finish_logical_artifact_transaction;
use crate::retention::index::{RetentionIndexToken, publish_known_path, reject_stale_delta};
use crate::retention::listing::artifact_retention_record_with_bytes_blocking;
use crate::retention::locks::{
    RetentionSweepPermit, record_retention_sweep_permit_failure, retention_sweep_admission_for_directory,
    retention_sweep_permit_blocking_with_deadline,
};

enum StageSource<'a> {
    Create {
        slot: NativeStageSlot,
        backing: Option<&'a str>,
    },
    Attach {
        home: &'a Path,
        deadline: tokio::time::Instant,
        existing_bytes: u64,
        base_lease: File,
    },
}

pub(super) struct StagedCanonicalOutput {
    pub(super) canonical: CanonicalToolResult,
    pub(super) metadata_budget: CanonicalMetadataBudget,
    pub(super) existing_bytes: Option<u64>,
    pub(super) prepared: PreparedCanonicalCommit,
    pub(super) segments: Vec<StagedLogicalSegment>,
    pub(super) base_lease: Option<File>,
    pub(super) _residency: Arc<File>,
    owner: StageOwner,
    // Field drop order keeps both permits through file cleanup and slot
    // release, including failed commits, cancellation and prefix retries.
    _admission: StageAdmission,
}

pub(super) struct PreparedCanonicalCommit {
    pub(super) budget: u64,
    pub(super) retained_bytes: u64,
    pub(super) complete: bool,
    pub(super) digest_matches_canonical: bool,
    pub(super) unavailable_ranges: Vec<CanonicalByteRange>,
    pub(super) metadata_bytes: Vec<u8>,
}

impl PreparedCanonicalCommit {
    pub(super) fn new(
        canonical: &CanonicalToolResult,
        id: ToolOutputArtifactId,
        metadata_budget: &CanonicalMetadataBudget,
        existing_bytes: Option<u64>,
        staged_segments: &[StagedLogicalSegment],
        limit: Option<u64>,
    ) -> Result<Self, String> {
        if !codex_utils_string::is_sha256_hex(&canonical.sha256)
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

pub(crate) fn namespace_inspection_failed(error: impl std::fmt::Display) -> String {
    format!("failed to inspect target artifact namespace: {error}")
}

const RETENTION_LOCK_LOST: &str = "lost the canonical artifact retention lock";
const METADATA_OVER_BUDGET: &str = "artifact metadata does not fit the retained-family budget";

fn commit_retention_permit(
    root: &Path,
    process_permit: OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
) -> Result<RetentionSweepPermit, String> {
    let lock_started = std::time::Instant::now();
    let permit = retention_sweep_permit_blocking_with_deadline(root, process_permit, Some(deadline));
    record_slow_artifact_commit_phase(root, "shared_lock", lock_started);
    permit.map_err(|error| {
        record_retention_sweep_permit_failure(root, &error);
        format!("failed to acquire canonical artifact retention lock: {error}")
    })
}

fn reconciliation_error(err: std::io::Error) -> String {
    format!("failed to reconcile artifact transactions: {err}")
}

fn begin_transaction_error(err: std::io::Error) -> String {
    format!("failed to begin artifact transaction: {err}")
}

fn metadata_write_error(err: std::io::Error) -> String {
    format!("failed to write artifact metadata: {err}")
}

fn failed_stage(
    canonical: &CanonicalToolResult,
    id: ToolOutputArtifactId,
    retained_bytes: u64,
    error: String,
) -> CanonicalOutputArtifact {
    CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes,
        complete: false,
        unavailable_ranges: normalized_unavailable_ranges(
            canonical.exact_bytes, &canonical.unavailable_ranges, retained_bytes,
        ),
        error: Some(error),
    }
}

impl StagedCanonicalOutput {
    fn stage(
        admission: StageAdmission,
        directory: PathBuf,
        id: ToolOutputArtifactId,
        canonical: CanonicalToolResult,
        metadata_budget: CanonicalMetadataBudget,
        residency: Arc<File>,
        source: StageSource<'_>,
    ) -> Result<Self, CanonicalOutputArtifact> {
        let existing_bytes = match &source {
            StageSource::Create { .. } => None,
            StageSource::Attach { existing_bytes, .. } => Some(*existing_bytes),
        };
        let retained_bytes = existing_bytes.unwrap_or_default();
        let failed = |error| failed_stage(&canonical, id, retained_bytes, error);
        let staged_end = metadata_budget
            .staged_end(canonical.bytes.len(), existing_bytes)
            .map_err(failed)?;
        let (slot, backing, base_lease) = match source {
            StageSource::Create { slot, backing } => (slot, backing, None),
            StageSource::Attach { home, deadline, base_lease, .. } => {
                // A verified exact reattachment already returned without
                // competing for a native slot or recovering a generation.
                let slot = acquire_native_stage_slot_blocking(home, deadline)
                    .map_err(|error| failed(error.to_string()))?;
                (slot, None, Some(base_lease))
            }
        };
        let owner = StageOwner::acquire(directory, id, slot).map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
        let shared = backing
            .filter(|_| staged_end == canonical.bytes.len())
            .and_then(|backing| create::stage_shared_source_backing(&owner, backing, &canonical));
        let (segments, base_lease) = if let Some((segments, lease)) = shared {
            (segments, Some(lease))
        } else {
            let segments = stage_logical_segments_blocking(
                &owner,
                &canonical.bytes[retained_bytes as usize..staged_end],
                retained_bytes,
                u32::from(existing_bytes.is_some()),
            ).map_err(|(start, path, error)| {
                let label = if existing_bytes.is_some() { "artifact segment " } else { "" };
                CanonicalOutputArtifact {
                    id: Some(id),
                    retained_bytes: start,
                    complete: false,
                    unavailable_ranges: vec![CanonicalByteRange::new(start, canonical.exact_bytes)],
                    error: Some(format!("failed to stage {label}`{}`: {error}", path.display())),
                }
            })?;
            (segments, base_lease)
        };
        let prepared = PreparedCanonicalCommit::new(
            &canonical, id, &metadata_budget, existing_bytes, &segments, None,
        ).map_err(failed)?;
        Ok(Self {
            canonical,
            metadata_budget,
            existing_bytes,
            prepared,
            segments,
            base_lease,
            _residency: residency,
            owner,
            _admission: admission,
        })
    }

    fn failed_install(&self, start: u64, staged_path: &Path, err: std::io::Error) -> CanonicalOutputArtifact {
        CanonicalOutputArtifact {
            id: Some(self.owner.id),
            retained_bytes: start,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(start, self.canonical.exact_bytes)],
            error: Some(format!(
                "failed to install staged artifact segment `{}`: {err}",
                staged_path.display()
            )),
        }
    }

    pub(super) fn failed(&self, error: String) -> CanonicalOutputArtifact {
        failed_stage(&self.canonical, self.owner.id, self.existing_bytes.unwrap_or_default(), error)
    }

    // Creation and attachment hold their own leases through the transaction
    // barrier. Only a committed family can publish a known retention delta.
    fn finish_transaction(
        &mut self,
        path: &Path,
        token: &RetentionIndexToken,
    ) -> CanonicalOutputArtifact {
        let prepared = &mut self.prepared;
        let error = match finish_logical_artifact_transaction(path) {
            Ok(()) => {
                // Segment and sidecar sizes are known without a directory scan.
                let disk_bytes = prepared.retained_bytes
                    .saturating_add(prepared.metadata_bytes.len() as u64);
                publish_known_path(
                    token, path, artifact_retention_record_with_bytes_blocking(path, disk_bytes),
                );
                None
            }
            Err(err) => {
                reject_stale_delta(token);
                Some(format!("failed to commit artifact transaction: {err}"))
            }
        };
        CanonicalOutputArtifact {
            id: Some(self.owner.id),
            retained_bytes: prepared.retained_bytes,
            complete: error.is_none() && prepared.complete,
            unavailable_ranges: std::mem::take(&mut prepared.unavailable_ranges),
            error,
        }
    }

    pub(super) fn prepare_smaller(
        mut self,
        retained_bytes: u64,
        deadline: tokio::time::Instant,
    ) -> Result<CanonicalOutputArtifact, Box<Self>> {
        if tokio::time::Instant::now() >= deadline {
            return Ok(self.failed("artifact retention changed during staged prefix preparation".into()));
        }
        self.prepared.metadata_bytes = Vec::new();
        match PreparedCanonicalCommit::new(
            &self.canonical, self.owner.id, &self.metadata_budget, self.existing_bytes,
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

pub(super) async fn commit_staged_canonical_output(
    mut staged: StagedCanonicalOutput,
    commit: impl Fn(
        StagedCanonicalOutput, OwnedSemaphorePermit, tokio::time::Instant,
    ) -> Result<CanonicalOutputArtifact, Box<StagedCanonicalOutput>>
        + Copy + Send + 'static,
) -> Result<CanonicalOutputArtifact, tokio::task::JoinError> {
    let (root, semaphore) = retention_sweep_admission_for_directory(&staged.owner.directory).await?;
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
                return tokio::task::spawn_blocking(move || staged.failed(error)).await;
            }
        };
        // Keep admission on the staged value through any retry. A detached
        // worker cleans it up before completion can run on the coordinator.
        match tokio::task::spawn_blocking(move || commit(staged, permit, deadline)).await? {
            Ok(artifact) => return Ok(artifact),
            Err(retry) => staged = *retry,
        }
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
