//! Owns a rollout record as handed to the writer with its capture time and origin.

use std::fs::File;
use std::sync::Arc;

use codex_protocol::ThreadId;
use codex_protocol::protocol::DiagnosticOrigin;
use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::RolloutItem;
use time::OffsetDateTime;

/// A native append can establish origin; copied (including unattributed)
/// history must not acquire a new origin at its destination.
pub enum DiagnosticOriginSource {
    Fresh(ThreadId),
    Captured(DiagnosticOrigin),
    /// Call provenance only; keep normal history admission and timestamps.
    Sampled(DiagnosticOrigin),
    Copied(DiagnosticOrigins),
}

impl DiagnosticOriginSource {
    pub fn origin_for(
        &self,
        index: usize,
        item: &RolloutItem,
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> Option<DiagnosticOrigin> {
        if !item.is_origin_diagnostic() {
            return None;
        }
        match self {
            Self::Fresh(_) if matches!(item, RolloutItem::ResponseItem(_)) => None,
            Self::Fresh(thread_id) => Some(DiagnosticOrigin::new(*thread_id, timestamp)),
            Self::Captured(origin) if index == 0 && matches!(item, RolloutItem::EventMsg(_)) => {
                Some(origin.clone())
            }
            Self::Sampled(origin) if index == 0 && matches!(item, RolloutItem::ResponseItem(_)) => {
                Some(origin.clone())
            }
            Self::Captured(_) | Self::Sampled(_) => None,
            Self::Copied(origins) => origins.get(&index).cloned(),
        }
    }
}

/// A rollout item paired with the instant it was handed to the recorder.
///
/// Records are coalesced and flushed in batches, and a batch can be rebased or
/// retried before it lands. Stamping at write time gave every record in a batch
/// the flush time instead of its own, so a record's timestamp described when
/// the writer got around to it rather than when it happened.
#[derive(Clone, Debug)]
pub(super) struct CapturedRolloutItem {
    pub(super) captured_at: OffsetDateTime,
    pub(super) item: CapturedRolloutPayload,
    pub(super) diagnostic_origin: Option<Box<DiagnosticOrigin>>,
    // Shared batch admission follows canonical records from enqueue through
    // persistence, including retries and in-place manifest compaction.
    pub(super) admission: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

#[derive(Clone, Debug)]
pub(super) enum CapturedRolloutPayload {
    Canonical(Arc<RolloutItem>),
    Artifact(Arc<CapturedRolloutArtifact>),
}

#[derive(Debug)]
pub(super) struct CapturedRolloutArtifact {
    pub(super) line: Vec<u8>,
    // Custody covers publication, queueing, retries and terminal durability.
    pub(super) _retention: File,
    pub(super) _sync_owner: Arc<crate::payload_artifact::PayloadSyncOwner>,
}

impl CapturedRolloutItem {
    pub(super) fn new(item: RolloutItem, captured_at: OffsetDateTime) -> Self {
        Self {
            captured_at,
            item: CapturedRolloutPayload::Canonical(Arc::new(item)),
            diagnostic_origin: None,
            admission: None,
        }
    }

    pub(super) fn canonical_item(&self) -> Option<&RolloutItem> {
        match &self.item {
            CapturedRolloutPayload::Canonical(item) => Some(item.as_ref()),
            CapturedRolloutPayload::Artifact(_) => None,
        }
    }

    /// Keeps the original capture time while replacing the payload, for the
    /// manifest encoding that rewrites an item in place.
    pub(super) fn with_item(&self, item: RolloutItem) -> Self {
        Self {
            captured_at: self.captured_at,
            item: CapturedRolloutPayload::Canonical(Arc::new(item)),
            diagnostic_origin: self.diagnostic_origin.clone(),
            admission: self.admission.clone(),
        }
    }
}
