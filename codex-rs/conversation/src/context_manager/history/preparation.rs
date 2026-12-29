//! The ordered pipeline that turns canonical history into a prepared projection.

use super::ContextManager;
use super::is_user_turn_boundary;
use super::prepared_cache::PreparedPromptItems;
use super::PreparedHistoryCacheEntry;
use super::PreparedHistoryPolicy;
use super::PreparedHistoryProjection;
use super::PreparedPromptInput;
use super::retirement::retired_reasoning_indices;
use super::weak_ptr_eq_arc;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use crate::context_manager::normalize;
use crate::context_manager::turn_advice::append_turn_advice_expiry_notices;
use crate::context::mcp_catalog_notice::project_mcp_catalog_notices;
use crate::context::PromptProvenanceSidecar;
use crate::stable_context::describe_sampling_context;
use crate::tool_history::SamplingProjectionAnchor;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use crate::context_manager::history::sampling_continuation::SamplingProjectionCacheEntry;
use crate::context_manager::history::restored_images::project_restored_user_images;
use crate::context_manager::history::sampling_continuation::apply_tool_history_projection;

const PROJECTION_SELECTED: &str = "selected provider-bound tool history projection";

impl ContextManager {
    pub(super) fn prepared_history_policy(
        &self,
        input_modalities: &[InputModality],
    ) -> PreparedHistoryPolicy {
        PreparedHistoryPolicy {
            supports_images: input_modalities.contains(&InputModality::Image),
            pressure_reasoning_retirement: self.pressure_reasoning_retirement,
        }
    }

    pub(super) fn prepare_history_projection(
        mut self,
        policy: PreparedHistoryPolicy,
    ) -> PreparedHistoryProjection {
        let source_items = Arc::downgrade(&self.items);
        let prepared = self
            .prepared_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .filter(|entry| {
                weak_ptr_eq_arc(&entry.source_items, &self.items)
                    && entry.projection_revision == self.projection_revision
                    && entry.prepared.policy == policy
            })
            .map(|entry| {
                entry.prepared.stable_context_manifest = entry
                    .prepared
                    .stable_context_manifest
                    .with_local_reused();
                entry.prepared.clone()
            });
        if let Some(projection) = prepared {
            if let Some(metrics) = codex_otel::global() {
                let _ = metrics.counter("codex.history.prepared_cache", 1, &[("result", "hit")]);
            }
            return projection;
        }
        if let Some(metrics) = codex_otel::global() {
            let _ = metrics.counter("codex.history.prepared_cache", 1, &[("result", "miss")]);
        }
        if policy.pressure_reasoning_retirement {
            // Check each proof against canonical positions before normalizing
            // or editing the sampling-only array.
            let retired = retired_reasoning_indices(&self.items);
            if !retired.is_empty() {
                let mut index = 0;
                Arc::make_mut(&mut self.items).retain(|_| {
                    let keep = !retired.contains(&index);
                    index += 1;
                    keep
                });
            }
        }
        let repaired_pairing = self.normalize_history();
        let mut normalized_items = Arc::unwrap_or_clone(self.items);
        crate::stable_context::retain_current_multi_agent_policy(&mut normalized_items);
        let omitted_restored_user_images = !policy.supports_images
            && project_restored_user_images(&mut normalized_items);
        append_turn_advice_expiry_notices(&mut normalized_items);
        project_mcp_catalog_notices(&mut normalized_items);
        // Retain the first of identical reinjections, including its identity
        // and turn metadata, so the prefix it belongs to keeps its bytes.
        let items: Arc<[ResponseItem]> =
            crate::stable_context::filter_unchanged_sampling_context_items(normalized_items).into();
        let has_user_request = items.iter().rev().any(|item| {
            matches!(item, ResponseItem::Message { role, .. } if role == "user")
                && is_user_turn_boundary(item)
                && !crate::stable_context::is_trusted_stable_context_item(item)
        });
        let stable_context_manifest = describe_sampling_context(&items, has_user_request);
        let mut prompt_provenance =
            PromptProvenanceSidecar::from_assembled_items(&items, &stable_context_manifest);
        prompt_provenance.set_tool_result_token_source(
            source_items.clone(), Arc::clone(&self.tool_result_token_counts),
        );
        let prepared = PreparedHistoryProjection {
            items: PreparedPromptItems::from_shared(items),
            stable_context_manifest,
            prompt_provenance,
            omitted_restored_user_images,
            policy,
        };
        *self
            .prepared_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(PreparedHistoryCacheEntry {
                source_items,
                projection_revision: self.projection_revision,
                prepared: prepared.clone(),
                // An output in a later suffix can change how the raw
                // unmatched calls pair. Rebuild rather than extend repairs.
                append_safe: !repaired_pairing,
                pending_source_items: None,
                pending_append: None,
            });
        prepared
    }

    /// Returns the history prepared for sending to the model. This applies a proper
    /// normalization and drops un-suited items. A text-only projection replaces
    /// optional restored user images with notices; required images still reach
    /// modality admission unchanged.
    pub fn prepare_for_sampling_prompt(
        self,
        input_modalities: &[InputModality],
    ) -> PreparedPromptInput {
        let tool_history = Arc::clone(&self.tool_history);
        let anchor_slot = Arc::clone(&self.sampling_projection_anchor);
        // Consumption/failure state can advance without changing prompt bytes.
        let history_extent = self.sampling_history_extent();
        let replay_snapshot = self.sampling_replay_snapshot();
        let policy = self.prepared_history_policy(input_modalities);
        let prepared = PreparedPromptInput {
            projection: self.prepare_history_projection(policy),
            replay_snapshot,
            history_extent,
        };
        let items = prepared.shared_items();
        let anchor = anchor_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let continuation = anchor.and_then(|anchor| {
            tool_history.project_continuation(&anchor.anchor, Arc::clone(&items))
                .map(|projected| (projected, anchor))
        });
        let (projected, anchor) = match continuation {
            Some((projected, anchor)) => {
                tracing::debug!(target: "codex_core::context_manager::history",
                    tool_history_projection_policy = "stable_sampling_continuation",
                    "{PROJECTION_SELECTED}"
                );
                (projected, Some(anchor))
            }
            None => {
                tracing::debug!(target: "codex_core::context_manager::history",
                    tool_history_projection_policy = "sampling_checkpoints",
                    "{PROJECTION_SELECTED}"
                );
                (tool_history.apply_checkpoint_pins(&items), None)
            }
        };
        let prepared =
            apply_tool_history_projection(prepared, Arc::clone(&projected), anchor.as_ref());
        *anchor_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(SamplingProjectionCacheEntry::new(
                SamplingProjectionAnchor {
                    prepared_items: items,
                    projected_items: projected,
                },
                &prepared.projection,
            ));
        prepared
    }

    pub(super) fn clear_sampling_projection_anchor(&mut self) {
        // Detach rather than clear in place: a snapshot that is still preparing
        // a prompt may publish into the old slot, and that stale anchor must not
        // prefix the next request.
        self.sampling_projection_anchor = Arc::new(StdMutex::new(None));
    }

    /// This function enforces a couple of invariants on the in-memory history:
    /// 1. every call (function/custom) has a corresponding output entry
    /// 2. every output has a corresponding call entry
    ///
    /// Image evidence is preserved; model compatibility is a request-admission decision.
    fn normalize_history(&mut self) -> bool {
        let items = Arc::make_mut(&mut self.items);
        // Host decision records are provenance, not developer instructions or
        // another user turn. Keep them only in raw/persisted history.
        items.retain(|item| !crate::user_decision::AcceptedUserDecision::is_native_snapshot(item));

        normalize::normalize_tool_history(items)
    }
}
