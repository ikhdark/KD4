//! Owns the read-only view of a prepared prompt that callers send.

use std::sync::Arc;

use codex_protocol::models::ResponseItem;

use crate::context::PromptProvenanceSidecar;
use crate::stable_context::StableContextManifest;
use super::SamplingHistoryExtent;
use super::SamplingReplaySnapshot;
use super::prepared_cache::PreparedHistoryProjection;

#[derive(Clone, Debug)]
pub struct PreparedPromptInput {
    pub(super) projection: PreparedHistoryProjection,
    pub(super) replay_snapshot: SamplingReplaySnapshot,
    pub(super) history_extent: SamplingHistoryExtent,
}

impl PreparedPromptInput {
    pub fn omitted_restored_user_images(&self) -> bool {
        self.projection.omitted_restored_user_images
    }

    pub fn history_extent(&self) -> SamplingHistoryExtent {
        self.history_extent
    }

    pub fn sampling_replay_snapshot(&self) -> SamplingReplaySnapshot {
        self.replay_snapshot.clone()
    }

    pub fn items(&self) -> &[ResponseItem] {
        self.projection.items.as_slice()
    }

    /// The prompt input. Every caller shares one flattened copy, which is also
    /// the one retry bookkeeping holds.
    pub fn shared_items(&self) -> Arc<[ResponseItem]> {
        self.projection.items.shared()
    }

    pub fn stable_context_manifest(&self) -> &StableContextManifest {
        &self.projection.stable_context_manifest
    }

    pub fn prompt_provenance(&self) -> &PromptProvenanceSidecar {
        &self.projection.prompt_provenance
    }
}
