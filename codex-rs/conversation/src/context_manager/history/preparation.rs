//! The ordered pipeline that turns canonical history into a prepared projection.

use super::ContextManager;
use super::is_user_turn_boundary;
use super::prepared_cache::PreparedHistoryFingerprint;
use super::prepared_cache::PreparedPromptItems;
use super::PreparedHistoryCacheEntry;
use super::PreparedHistoryPolicy;
use super::PreparedHistoryProjection;
use super::PreparedPromptInput;
use super::retirement::evict_resolved_reasoning;
use super::retirement::retired_reasoning_indices;
use super::weak_ptr_eq_arc;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use crate::context_manager::normalize;
use crate::context_manager::turn_advice::append_turn_advice_expiry_notices;
use crate::context_manager::turn_advice::retire_expired_turn_advice;
use crate::context::mcp_catalog_notice::project_mcp_catalog_notices;
use crate::context::PromptProvenanceSidecar;
use crate::stable_context::project_stable_context;
use crate::stable_context::StableContextTarget;
use crate::tool_history::SamplingProjectionAnchor;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use crate::context_manager::history::sampling_continuation::SamplingProjectionCacheEntry;
use crate::context_manager::history::plan_receipt_projection::project_update_plan_history;
use crate::context_manager::history::restored_images::project_restored_user_images;
use crate::context_manager::history::sampling_continuation::apply_tool_history_projection;

const PREPARED_HISTORY_POLICY_VERSION: u16 = 8;

impl ContextManager {
    /// Returns the history prepared for sending to the model. This applies a proper
    /// normalization and drops un-suited items. A text-only projection replaces
    /// optional restored user images with notices; required images still reach
    /// modality admission unchanged.
    pub fn for_prompt(self, input_modalities: &[InputModality]) -> Vec<ResponseItem> {
        self.prepare_for_prompt(input_modalities).items().to_vec()
    }

    pub fn prepare_for_prompt(
        self,
        input_modalities: &[InputModality],
    ) -> PreparedPromptInput {
        self.prepare_for_prompt_target(input_modalities, StableContextTarget::FailOpen)
    }


    pub(super) fn prepared_history_policy(
        &self,
        input_modalities: &[InputModality],
        stable_context_target: StableContextTarget,
    ) -> PreparedHistoryPolicy {
        PreparedHistoryPolicy {
            version: PREPARED_HISTORY_POLICY_VERSION,
            supports_images: input_modalities.contains(&InputModality::Image),
            stable_context_target,
            pressure_reasoning_retirement: self.pressure_reasoning_retirement
                && stable_context_target == StableContextTarget::Sampling,
        }
    }

    fn prepare_for_prompt_target(
        self,
        input_modalities: &[InputModality],
        stable_context_target: StableContextTarget,
    ) -> PreparedPromptInput {
        // Consumption/failure state can advance without changing prompt bytes.
        let history_extent = self.sampling_history_extent();
        let replay_snapshot = self.sampling_replay_snapshot();
        let policy = self.prepared_history_policy(input_modalities, stable_context_target);
        let projection = self.prepare_history_projection(policy);
        PreparedPromptInput {
            projection,
            replay_snapshot,
            history_extent,
        }
    }

    pub(super) fn prepare_history_projection(
        mut self,
        policy: PreparedHistoryPolicy,
    ) -> PreparedHistoryProjection {
        let stable_context_target = policy.stable_context_target;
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
                    .with_local_reused(/*local_reused*/ true);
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
            // or editing the sampling-only array. Legacy checkpoints have no
            // proof and never cause speculative reasoning eviction.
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
        if stable_context_target != StableContextTarget::Sampling {
            let items = Arc::make_mut(&mut self.items);
            evict_resolved_reasoning(items);
            // Provider-held assistant calls and their outputs must remain verbatim
            // until an explicit reset. Compact plan history only for reset prompts.
            project_update_plan_history(items);
        }
        let repaired_pairing = self.normalize_history();
        let mut normalized_items = Arc::unwrap_or_clone(self.items);
        normalized_items.retain(|item| !crate::stable_context::is_empty_replayed_context(item));
        crate::stable_context::retain_current_multi_agent_policy(&mut normalized_items);
        let omitted_restored_user_images = !policy.supports_images
            && project_restored_user_images(&mut normalized_items);
        if stable_context_target == StableContextTarget::Sampling {
            append_turn_advice_expiry_notices(&mut normalized_items);
        } else {
            retire_expired_turn_advice(&mut normalized_items);
        }
        project_mcp_catalog_notices(
            &mut normalized_items,
            stable_context_target != StableContextTarget::Sampling,
        );
        let projection = if stable_context_target == StableContextTarget::Sampling {
            // Remove identical reinjections before latest-wins retirement. If
            // retirement runs first, it deletes the original prefix item even
            // when the new value is unchanged. Retain the first item (including
            // its identity and turn metadata); changed values still retire below.
            normalized_items =
                crate::stable_context::filter_unchanged_sampling_context_items(normalized_items);
            if normalized_items.iter().rev().any(|item| {
                matches!(item, ResponseItem::Message { role, .. } if role == "user")
                    && is_user_turn_boundary(item)
                    && !crate::stable_context::is_trusted_stable_context_item(item)
            }) {
                crate::stable_context::project_sampling_history_with_receipt(normalized_items)
            } else {
                project_stable_context(normalized_items.into(), StableContextTarget::FailOpen)
            }
        } else {
            // Keep context updates at their original positions.
            project_stable_context(normalized_items.into(), StableContextTarget::FailOpen)
        };
        debug_assert_eq!(projection.items, projection.fallback_items);
        let items = projection.items;
        let mut prompt_provenance =
            PromptProvenanceSidecar::from_assembled_items(&items, &projection.manifest);
        prompt_provenance.set_tool_result_token_source(
            source_items.clone(), Arc::clone(&self.tool_result_token_counts),
        );
        let fingerprint =
            PreparedHistoryFingerprint::new(&items, &projection.manifest, policy).ok();
        let projected_items = items;
        let items = PreparedPromptItems::from_shared(Arc::clone(&projected_items));
        let fallback_items = items.clone();
        let prepared = PreparedHistoryProjection {
            unreplaced_items: items.clone(),
            unreplaced_fallback_items: fallback_items.clone(),
            items,
            fallback_items,
            tool_history_substitutions: Arc::from([]),
            fallback_tool_history_substitutions: Arc::from([]),
            stable_context_manifest: projection.manifest,
            prompt_provenance,
            fingerprint,
            omitted_restored_user_images,
            policy,
        };
        if prepared.fingerprint.is_some() {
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
        }
        prepared
    }

    pub fn prepare_for_sampling_prompt(
        self,
        input_modalities: &[InputModality],
    ) -> PreparedPromptInput {
        let target = StableContextTarget::Sampling;
        let tool_history = Arc::clone(&self.tool_history);
        let anchor_slot = Arc::clone(&self.sampling_projection_anchor);
        let prepared = self.prepare_for_prompt_target(input_modalities, target);
        let items = prepared.shared_items();
        let fallback_items = prepared.shared_fallback_items();
        let shares_input = Arc::ptr_eq(&items, &fallback_items);
        let continuation = if shares_input {
            let anchor = anchor_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            anchor.and_then(|anchor| {
                tool_history.project_continuation(&anchor.anchor, Arc::clone(&items))
                    .map(|projection| (projection, anchor))
            })
        } else {
            None
        };
        let (projection, anchor) = match continuation {
            Some((projection, anchor)) => {
                tracing::debug!(target: "codex_core::context_manager::history",
                    tool_history_projection_policy = "stable_sampling_continuation",
                    "selected provider-bound tool history projection"
                );
                (projection, Some(anchor))
            }
            None => {
                tracing::debug!(target: "codex_core::context_manager::history",
                    tool_history_projection_policy = "sampling_checkpoints",
                    "selected provider-bound tool history projection"
                );
                (tool_history.project_sampling(Arc::clone(&items)), None)
            }
        };
        // Most prompts have identical sampling and fallback input. Reuse this
        // request's projection, including its substitutions;
        // a distinct fallback must still be projected independently.
        let fallback_projection = if shares_input {
            projection.clone()
        } else {
            tool_history.project_sampling(fallback_items)
        };
        let prepared =
            apply_tool_history_projection(prepared, projection.clone(), fallback_projection, anchor.as_ref());
        if shares_input {
            *anchor_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(SamplingProjectionCacheEntry::new(
                    SamplingProjectionAnchor {
                        prepared_items: items,
                        projection,
                    },
                    &prepared.projection,
                ));
        }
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
