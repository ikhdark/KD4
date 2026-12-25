//! Owns the read-only view of a prepared prompt that callers send.

use std::sync::Arc;

use codex_protocol::models::ResponseItem;

use crate::context::PromptProvenanceSidecar;
use crate::stable_context::StableContextManifest;
use crate::tool_history::ToolHistorySubstitution;
use super::SamplingHistoryExtent;
use super::SamplingReplaySnapshot;
use super::prepared_cache::PreparedHistoryProjection;

pub type SharedPromptProjections = [Arc<[ResponseItem]>; 4];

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

    pub fn shared_items(&self) -> Arc<[ResponseItem]> {
        self.projection.items.shared()
    }

    pub fn shared_fallback_items(&self) -> Arc<[ResponseItem]> {
        self.projection.fallback_items.shared()
    }



    pub fn tool_history_substitutions(&self) -> Arc<[ToolHistorySubstitution]> {
        Arc::clone(&self.projection.tool_history_substitutions)
    }

    pub fn fallback_tool_history_substitutions(&self) -> Arc<[ToolHistorySubstitution]> {
        Arc::clone(&self.projection.fallback_tool_history_substitutions)
    }

    pub fn stable_context_manifest(&self) -> &StableContextManifest {
        &self.projection.stable_context_manifest
    }

    pub fn prompt_provenance(&self) -> &PromptProvenanceSidecar {
        &self.projection.prompt_provenance
    }

    pub fn fingerprint(&self) -> Option<[u8; 32]> {
        self.projection
            .fingerprint
            .as_ref()
            .map(|fingerprint| fingerprint.digest)
    }

    /// The four representations in `Prompt` input order: items, stable-context
    /// fallback, tool-history fallback, and both fallbacks. Acknowledged
    /// tool-search schemas keep their bytes because they are part of the cached
    /// prefix. Projections sharing storage share one flattened copy, which is
    /// also the one retry bookkeeping holds.
    pub fn shared_prompt_projections(&self) -> SharedPromptProjections {
        [
            self.projection.items.shared(),
            self.projection.fallback_items.shared(),
            self.projection.unreplaced_items.shared(),
            self.projection.unreplaced_fallback_items.shared(),
        ]
    }
}
