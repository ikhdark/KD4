use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::turn_timing::{TurnTimingState, TurnTimingStateInner};

/// Short, independent ingress for additive tool-output measurements.
#[derive(Default)]
pub(in crate::turn_timing) struct ProjectionTiming {
    tool_output_truncation_count: u32,
    tool_output_projected_token_count: u64,
    tool_output_canonical_byte_count: u64,
    tool_output_canonical_token_count: u64,
    tool_output_model_byte_count: u64,
    tool_output_model_token_count: u64,
    tool_output_artifact_creation_count: u32,
    tool_output_artifact_reuse_count: u32,
    tool_output_projection_truncation_count: u32,
    tool_output_omitted_section_count: u64,
    truncation_pending: bool,
}

impl ProjectionTiming {
    fn merge_into(self, state: &mut TurnTimingStateInner) {
        state.counters.tool_output_truncation_count = state.counters.tool_output_truncation_count.saturating_add(self.tool_output_truncation_count);
        state.counters.tool_output_projected_token_count = state.counters.tool_output_projected_token_count.saturating_add(self.tool_output_projected_token_count);
        state.counters.tool_output_canonical_byte_count = state.counters.tool_output_canonical_byte_count.saturating_add(self.tool_output_canonical_byte_count);
        state.counters.tool_output_canonical_token_count = state.counters.tool_output_canonical_token_count.saturating_add(self.tool_output_canonical_token_count);
        state.counters.tool_output_model_byte_count = state.counters.tool_output_model_byte_count.saturating_add(self.tool_output_model_byte_count);
        state.counters.tool_output_model_token_count = state.counters.tool_output_model_token_count.saturating_add(self.tool_output_model_token_count);
        state.counters.tool_output_artifact_creation_count = state.counters.tool_output_artifact_creation_count.saturating_add(self.tool_output_artifact_creation_count);
        state.counters.tool_output_artifact_reuse_count = state.counters.tool_output_artifact_reuse_count.saturating_add(self.tool_output_artifact_reuse_count);
        state.counters.tool_output_projection_truncation_count = state.counters.tool_output_projection_truncation_count.saturating_add(self.tool_output_projection_truncation_count);
        state.counters.tool_output_omitted_section_count = state.counters.tool_output_omitted_section_count.saturating_add(self.tool_output_omitted_section_count);
        state.tool_output_truncation_pending_continuation |= self.truncation_pending;
    }
}

impl TurnTimingState {
    pub fn record_tool_router_reuse(&self) {
        let mut state = self.state();
        state.counters.tool_router_reuse_count =
            state.counters.tool_router_reuse_count.saturating_add(1);
    }

    pub fn record_tool_router_rebuild(&self) {
        let mut state = self.state();
        state.counters.tool_router_rebuild_count =
            state.counters.tool_router_rebuild_count.saturating_add(1);
    }

    fn projection_timing(&self) -> std::sync::MutexGuard<'_, ProjectionTiming> {
        self.projection_timing.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(in crate::turn_timing) fn drain_projection_timing(&self, state: &mut TurnTimingStateInner) {
        let pending = std::mem::take(&mut *self.projection_timing());
        pending.merge_into(state);
        let reuse = self.projection_source_reuse.swap(0, Ordering::Relaxed);
        let fallback = self.projection_source_fallback.swap(0, Ordering::Relaxed);
        let counters = &mut state.counters;
        counters.projection_source_dependencies_reuse_count =
            counters.projection_source_dependencies_reuse_count.saturating_add(reuse);
        counters.projection_source_dependencies_fallback_count =
            counters.projection_source_dependencies_fallback_count.saturating_add(fallback);
    }

    pub fn record_projection_source_dependencies_reuse(&self) {
        let _ = self.projection_source_reuse.try_update(
            Ordering::Relaxed, Ordering::Relaxed, |count| count.checked_add(1),
        );
    }

    pub fn record_projection_source_dependencies_fallback(&self) {
        let _ = self.projection_source_fallback.try_update(
            Ordering::Relaxed, Ordering::Relaxed, |count| count.checked_add(1),
        );
    }

    pub async fn record_projection_source_dependencies_reuse_async(self: &Arc<Self>) {
        self.record_projection_source_dependencies_reuse();
    }

    pub async fn record_projection_source_dependencies_fallback_async(self: &Arc<Self>) {
        self.record_projection_source_dependencies_fallback();
    }

    /// Count reduction at the native command -> JavaScript boundary separately
    /// from outer projection. The script can recover it in-cell, so this does
    /// not attribute a provider continuation or count the same tokens twice.
    pub fn record_nested_tool_output_reduction(&self) {
        let mut state = self.state();
        state.counters.tool_output_truncation_count = state
            .counters
            .tool_output_truncation_count
            .saturating_add(1);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_tool_output_projection_facts(
        &self,
        canonical_bytes: u64,
        canonical_tokens: u64,
        model_bytes: u64,
        model_tokens: u64,
        artifact_created: bool,
        artifact_reused: bool,
        projection_truncated: bool,
        omitted_sections: u64,
        provider_visible: bool,
    ) {
        let mut pending = self.projection_timing();
        pending.tool_output_truncation_count = pending.tool_output_truncation_count
            .saturating_add(u32::from(projection_truncated));
        pending.tool_output_projected_token_count = pending.tool_output_projected_token_count
            .saturating_add(model_tokens);
        pending.tool_output_canonical_byte_count = pending.tool_output_canonical_byte_count
            .saturating_add(canonical_bytes);
        pending.tool_output_canonical_token_count = pending.tool_output_canonical_token_count
            .saturating_add(canonical_tokens);
        pending.tool_output_model_byte_count = pending.tool_output_model_byte_count
            .saturating_add(model_bytes);
        pending.tool_output_model_token_count = pending.tool_output_model_token_count
            .saturating_add(model_tokens);
        pending.tool_output_artifact_creation_count = pending.tool_output_artifact_creation_count
            .saturating_add(u32::from(artifact_created));
        pending.tool_output_artifact_reuse_count = pending.tool_output_artifact_reuse_count
            .saturating_add(u32::from(artifact_reused));
        pending.tool_output_projection_truncation_count = pending.tool_output_projection_truncation_count
            .saturating_add(u32::from(projection_truncated));
        pending.tool_output_omitted_section_count = pending.tool_output_omitted_section_count
            .saturating_add(omitted_sections);
        if provider_visible && (projection_truncated || omitted_sections > 0) {
            pending.truncation_pending = true;
        }
    }

    /// Keep contended timing bookkeeping off the async tool-dispatch worker.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_tool_output_projection_facts_async(
        self: &Arc<Self>,
        canonical_bytes: u64,
        canonical_tokens: u64,
        model_bytes: u64,
        model_tokens: u64,
        artifact_created: bool,
        artifact_reused: bool,
        projection_truncated: bool,
        omitted_sections: u64,
        provider_visible: bool,
    ) {
        self.record_tool_output_projection_facts(
            canonical_bytes, canonical_tokens, model_bytes, model_tokens,
            artifact_created, artifact_reused, projection_truncated, omitted_sections,
            provider_visible,
        );
    }

    pub fn record_tool_output_recovery(&self, in_cell: bool, retruncation_count: u32) {
        let mut state = self.state();
        if in_cell {
            state.counters.tool_output_in_cell_recovery_call_count = state
                .counters
                .tool_output_in_cell_recovery_call_count
                .saturating_add(1);
        } else {
            state.counters.tool_output_recovery_call_count = state
                .counters
                .tool_output_recovery_call_count
                .saturating_add(1);
            state.tool_output_recovery_read_pending_continuation = true;
        }
        state.counters.tool_output_recovery_retruncation_count = state
            .counters
            .tool_output_recovery_retruncation_count
            .saturating_add(retruncation_count);
    }

    /// A cell delivery carrying recovered evidence exceeded its visible output
    /// budget, so that evidence was truncated again. Direct recovery is exempt
    /// from generic re-projection and records its exact zero at the read.
    pub fn record_tool_output_recovery_retruncation(&self) {
        let mut state = self.state();
        state.counters.tool_output_recovery_retruncation_count = state
            .counters
            .tool_output_recovery_retruncation_count
            .saturating_add(1);
    }

    pub fn record_tool_output_artifact_reread(&self) {
        let mut state = self.state();
        state.counters.tool_output_artifact_reread_count = state
            .counters
            .tool_output_artifact_reread_count
            .saturating_add(1);
    }
}
