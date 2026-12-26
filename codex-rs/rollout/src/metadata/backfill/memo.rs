//! Owns which earlier read outcomes a later pass may reuse.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use crate::metadata::backfill::discovery::BackfillDiscovery;
use crate::metadata::source_fence::RolloutSourceVersion;
use crate::payload_artifact::PayloadDependencyVersion;
use super::super::scan::MetadataSourceCoverage;
use super::super::scan::is_repairable_payload_gap;
use super::super::scan::metadata_source_coverage;
use super::super::scan::unsupported_rollout_dependencies;

/// Outcomes one runtime already reconciled, keyed by discovered rollout path.
///
/// Reuse requires an unchanged physical source. A provisional or unsupported
/// result also requires its independently mutable payload dependencies to match.
#[derive(Default)]
pub(crate) struct BackfillMemo {
    pub(super) entries: HashMap<PathBuf, BackfillMemoEntry>,
    pub(super) last_pass: Option<PassRemainder>,
    pub(super) discovery: Option<BackfillDiscovery>,
    pub(super) reported_payload_gaps: usize,
}

/// What a pass that claimed the backfill lease left unsettled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PassRemainder {
    /// Every rollout after the checkpoint settled with complete metadata coverage.
    Settled,
    /// Discovery retained a traversal cursor after a bounded slice. The caller
    /// may continue with this memo while its overall deadline permits.
    DiscoveryPending,
    /// The bounded pass stopped with work left; its checkpoint is durable.
    Stopped,
    /// A failure a retry may resolve remains.
    Unresolved,
}

pub(in crate::metadata) struct BackfillMemoEntry {
    pub(super) source: RolloutSourceVersion,
    pub(super) outcome: BackfillMemoOutcome,
    pub(super) observed_at: std::time::Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::metadata) enum BackfillMemoStatus {
    Settled,
    PayloadGap,
    MissingCanonicalMetadata,
    Unsupported,
}

pub(in crate::metadata) enum BackfillMemoOutcome {
    /// Reconciled with canonical session metadata.
    Settled,
    /// The rollout cannot prove a canonical identity or parent at this revision.
    MissingCanonicalMetadata,
    /// Indexed provisionally with an unreadable session metadata payload. It cannot
    /// certify lineage or advance the checkpoint. Retry when the rollout or its
    /// payload dependencies change; `None` until a confirming read stamps them.
    PayloadGap(Option<Vec<PayloadDependencyVersion>>),
    /// Unsupported by this binary; do not advance coverage through it.
    Unsupported(Vec<PayloadDependencyVersion>),
}

impl BackfillMemo {
    /// Returns the last disposition only while its inputs still match.
    pub(super) async fn reusable_outcome(
        &self,
        path: &Path,
        source: &RolloutSourceVersion,
    ) -> Option<BackfillMemoStatus> {
        source.stamp.as_ref()?;
        let entry = self.entries.get(path).filter(|entry| entry.source == *source)?;
        match &entry.outcome {
            BackfillMemoOutcome::Settled => Some(BackfillMemoStatus::Settled),
            BackfillMemoOutcome::MissingCanonicalMetadata => {
                Some(BackfillMemoStatus::MissingCanonicalMetadata)
            }
            BackfillMemoOutcome::PayloadGap(Some(dependencies)) => {
                if entry.observed_at.elapsed() >= std::time::Duration::from_secs(30) {
                    return None;
                }
                crate::payload_artifact::payload_versions_match(dependencies)
                    .await
                    .then_some(BackfillMemoStatus::PayloadGap)
            }
            BackfillMemoOutcome::PayloadGap(None) => None,
            BackfillMemoOutcome::Unsupported(dependencies) => {
                (dependencies.is_empty()
                    || crate::payload_artifact::payload_versions_match(dependencies).await)
                    .then_some(BackfillMemoStatus::Unsupported)
            }
        }
    }

    /// A gap already seen at this exact rollout version: the rollout has stopped
    /// changing, so stamping its payloads now lets the next read confirm the gap.
    pub(super) fn payload_gap_at(&self, path: &Path, source: &RolloutSourceVersion) -> bool {
        source.stamp.is_some()
            && self.entries.get(path).is_some_and(|entry| {
                entry.source == *source && matches!(entry.outcome, BackfillMemoOutcome::PayloadGap(_))
            })
    }

    /// What the latest [`backfill_sessions_until`] call left unsettled; `None`
    /// when that call did not claim the lease and run a pass.
    pub(crate) fn last_pass_remainder(&self) -> Option<PassRemainder> {
        self.last_pass
    }
}

pub(in crate::metadata) fn apply_backfill_memo_updates(
    memo: &mut BackfillMemo,
    updates: &mut Vec<(PathBuf, Option<BackfillMemoEntry>)>,
) {
    for (path, entry) in updates.drain(..) {
        match entry {
            Some(entry) => {
                memo.entries.insert(path, entry);
            }
            None => {
                memo.entries.remove(&path);
            }
        }
    }
}

// Revoke coverage and remember the read from the same classification. A
// transient I/O error proves no gap and must not become a reusable outcome.
pub(super) fn observed_outcome(
    extraction: Result<&codex_state::ExtractionOutcome, &anyhow::Error>,
    gap_dependencies: Option<Vec<crate::PayloadDependencyVersion>>,
) -> Option<BackfillMemoOutcome> {
    match extraction {
        Ok(outcome) => Some(match metadata_source_coverage(outcome) {
            MetadataSourceCoverage::PayloadGap => BackfillMemoOutcome::PayloadGap(gap_dependencies),
            MetadataSourceCoverage::MissingCanonicalMetadata => {
                BackfillMemoOutcome::MissingCanonicalMetadata
            }
            MetadataSourceCoverage::Complete => BackfillMemoOutcome::Settled,
        }),
        Err(error) if error.downcast_ref::<std::io::Error>()
            .is_none_or(|error| error.kind() == std::io::ErrorKind::InvalidData) =>
        {
            Some(BackfillMemoOutcome::MissingCanonicalMetadata)
        }
        Err(error) if is_repairable_payload_gap(error) => {
            Some(BackfillMemoOutcome::PayloadGap(gap_dependencies))
        }
        Err(error) => unsupported_rollout_dependencies(error)
            .map(|dependencies| BackfillMemoOutcome::Unsupported(dependencies.to_vec())),
    }
}
