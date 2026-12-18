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
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use crate::context_manager::normalize;
use crate::context_manager::turn_advice::append_turn_advice_expiry_notices;
use crate::context_manager::turn_advice::retire_expired_turn_advice;
use crate::context::mcp_catalog_notice::project_mcp_catalog_notices;
use crate::context::PromptProvenanceSidecar;
use crate::stable_context::project_stable_context;
use crate::stable_context::StableContextManifest;
use crate::stable_context::StableContextTarget;
use crate::tool_history::SamplingProjectionAnchor;
use crate::tool_history::ToolHistoryProjection;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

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
            evict_resolved_reasoning(Arc::make_mut(&mut self.items));
        }
        // Provider-held assistant calls and their outputs must remain verbatim
        // until an explicit reset. Compact plan history only for reset prompts.
        if stable_context_target != StableContextTarget::Sampling {
            project_update_plan_history(Arc::make_mut(&mut self.items));
        }
        let repaired_pairing = self.normalize_history();
        let mut normalized_items = Arc::unwrap_or_clone(self.items);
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
            // Selected-skill injections follow the user item. Deduplicate
            // there on first presentation, not when a later user item moves
            // them into the prefix. Other updates stay in chronological order.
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
        if shares_input {
            let anchor = anchor_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(projection) = anchor.as_ref().and_then(|anchor| {
                tool_history.project_continuation(&anchor.anchor, Arc::clone(&items))
            }) {
                tracing::debug!(target: "codex_core::context_manager::history",
                    tool_history_projection_policy = "stable_sampling_continuation",
                    "selected provider-bound tool history projection"
                );
                let prepared = apply_tool_history_projection(
                    prepared,
                    projection.clone(),
                    projection.clone(),
                    anchor.as_ref(),
                );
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
                return prepared;
            }
        }
        tracing::debug!(target: "codex_core::context_manager::history",
            tool_history_projection_policy = "sampling_checkpoints",
            "selected provider-bound tool history projection"
        );
        let projection = tool_history.project_sampling(Arc::clone(&items));
        // Most prompts have identical sampling and fallback input. Reuse this
        // request's projection, including its substitutions;
        // a distinct fallback must still be projected independently.
        let fallback_projection = if shares_input {
            projection.clone()
        } else {
            tool_history.project_sampling(fallback_items)
        };
        let prepared =
            apply_tool_history_projection(prepared, projection.clone(), fallback_projection, None);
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

fn project_update_plan_history(items: &mut Vec<ResponseItem>) {
    let counterparts = crate::tool_occurrence::pairs(items);
    let update_calls = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            ResponseItem::FunctionCall {
                name,
                namespace: None,
                call_id,
                ..
            } if name == "update_plan" => Some((index, call_id.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    // Rejections/cancellation after an accepted update remain verbatim. They
    // must not resurrect every obsolete checklist in compaction input.
    let latest = update_calls.iter().rev().find_map(|(call_index, _)| {
        let output_index = counterparts[*call_index]?;
        let item = &items[output_index];
        let ResponseItem::FunctionCallOutput { output, .. } = item else {
            return None;
        };
        if output.success == Some(false) {
            return None;
        }
        let FunctionCallOutputBody::Text(text) = &output.body else {
            return None;
        };
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        value.get("current_plan").filter(|plan| plan.is_object())?;
        Some((*call_index, output_index, value))
    });
    let Some((latest_call_index, latest_output_index, mut authoritative_output)) = latest else {
        return;
    };
    // The relay preserves dispatch order, not durable plan-publication
    // order. Distinct status updates from the same sampling step can both
    // commit. Overlapping successful calls therefore have no authoritative
    // order in the model-visible transcript; leave their receipts unchanged.
    if update_calls.iter().any(|(call_index, _)| {
        *call_index != latest_call_index
            && *call_index < latest_output_index
            && counterparts[*call_index].is_none_or(|output_index| {
                output_index > latest_call_index
                    && matches!(&items[output_index], ResponseItem::FunctionCallOutput { output, .. }
                        if output.success != Some(false))
            })
    }) {
        return;
    }
    let Some(output_object) = authoritative_output.as_object_mut() else {
        return;
    };
    output_object.remove("normalized_plan");
    output_object.insert(
        "superseded_updates".to_string(),
        serde_json::json!(
            update_calls
                .iter()
                .filter(|(index, _)| *index < latest_call_index)
                .count()
        ),
    );

    let mut projected_call = items[latest_call_index].clone();
    let ResponseItem::FunctionCall { arguments, .. } = &mut projected_call else {
        return;
    };
    *arguments = serde_json::json!({
        "projected": "authoritative current plan is in the tool output"
    })
    .to_string();
    let mut projected_output = items[latest_output_index].clone();
    let ResponseItem::FunctionCallOutput { output, .. } = &mut projected_output else {
        return;
    };
    output.body = FunctionCallOutputBody::Text(authoritative_output.to_string());

    let update_item_indices = update_calls
        .iter()
        .filter_map(|(index, _)| {
            if *index > latest_call_index {
                return None;
            }
            let output_index = counterparts[*index]?;
            let accepted = {
                let item = &items[output_index];
                let ResponseItem::FunctionCallOutput { output, .. } = item else {
                    return None;
                };
                output.success != Some(false)
                    && output.body.to_text().is_some_and(|text| {
                        serde_json::from_str::<serde_json::Value>(&text)
                            .is_ok_and(|value| value["current_plan"].is_object())
                    })
            };
            accepted.then_some([*index, output_index])
        })
        .flatten()
        .collect::<BTreeSet<_>>();
    let mut index = 0;
    let mut retained = 0;
    let mut insertion_index = 0;
    items.retain(|_| {
        if index == latest_call_index {
            insertion_index = retained;
        }
        let belongs_to_update_plan = update_item_indices.contains(&index);
        index += 1;
        retained += usize::from(!belongs_to_update_plan);
        !belongs_to_update_plan
    });
    items.splice(
        insertion_index..insertion_index,
        [projected_call, projected_output],
    );
}

fn project_restored_user_images(items: &mut [ResponseItem]) -> bool {
    let mut omitted = false;
    for item in items {
        if let Some(projected) = restored_user_image_projection(item) {
            *item = projected;
            omitted = true;
        }
    }
    omitted
}

// Live user images are marked required before history admission. Only the
// optional user-message form restored from history may be replaced; tool and
// generated images have no such omission contract.
pub(super) fn restored_user_image_projection(item: &ResponseItem) -> Option<ResponseItem> {
    let ResponseItem::Message {
        id,
        role,
        content,
        phase,
        internal_chat_message_metadata_passthrough,
    } = item else {
        return None;
    };
    let optional_image = |part: &ContentItem| {
        matches!(part, ContentItem::InputImage { required: false, .. })
    };
    if role != "user" || !content.iter().any(optional_image) {
        return None;
    }
    Some(ResponseItem::Message {
        id: id.clone(),
        role: role.clone(),
        content: content.iter().map(|part| {
            if optional_image(part) {
                ContentItem::InputText {
                    text: "[This restored image is not available to the current text-only model. Switch to an image-capable model if the image is needed.]".to_string(),
                }
            } else {
                part.clone()
            }
        }).collect(),
        phase: phase.clone(),
        internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough.clone(),
    })
}

/// Keep measurement state with the exact projection it describes. A verified
/// continuation can extend it without hashing or classifying the sent prefix.
#[derive(Clone, Debug)]
pub(super) struct SamplingProjectionCacheEntry {
    pub(super) anchor: SamplingProjectionAnchor,
    fingerprint: Option<PreparedHistoryFingerprint>,
    prompt_provenance: PromptProvenanceSidecar,
    stable_context_manifest: StableContextManifest,
    policy: PreparedHistoryPolicy,
}

impl SamplingProjectionCacheEntry {
    fn new(anchor: SamplingProjectionAnchor, prepared: &PreparedHistoryProjection) -> Self {
        Self {
            anchor,
            fingerprint: prepared.fingerprint.clone(),
            prompt_provenance: prepared.prompt_provenance.clone(),
            stable_context_manifest: prepared.stable_context_manifest.clone(),
            policy: prepared.policy,
        }
    }

    fn metadata_matches(&self, prepared: &PreparedHistoryProjection) -> bool {
        let previous = &self.stable_context_manifest;
        let current = &prepared.stable_context_manifest;
        self.policy == prepared.policy
            && previous.fingerprint() == current.fingerprint()
            && previous.projection_enabled() == current.projection_enabled()
            && previous.fail_open() == current.fail_open()
            // The fingerprint excludes DynamicHistory, but provenance reads
            // every component. Ignore only the measurement-only reuse marker.
            && previous.components().len() == current.components().len()
            && previous.components().iter().zip(current.components()).all(
                |(previous, current)| {
                    previous.kind == current.kind
                        && previous.identity == current.identity
                        && previous.active == current.active
                        && previous.disposition == current.disposition
                },
            )
    }
}

fn apply_tool_history_projection(
    mut input: PreparedPromptInput,
    projection: ToolHistoryProjection,
    fallback_projection: ToolHistoryProjection,
    // Only supplied after project_continuation has proven
    // that this projection extends the anchor. Do not compare that prefix again.
    continuation: Option<&SamplingProjectionCacheEntry>,
) -> PreparedPromptInput {
    let prepared = &mut input.projection;
    let prepared_items = prepared.items.shared();
    let prepared_unreplaced_items = if prepared
        .unreplaced_items
        .shares_storage_with(&prepared.items)
    {
        Arc::clone(&prepared_items)
    } else {
        prepared.unreplaced_items.shared()
    };
    let prepared_fallback_items = prepared.fallback_items.shared();
    let prepared_unreplaced_fallback_items = if prepared
        .unreplaced_fallback_items
        .shares_storage_with(&prepared.fallback_items)
    {
        Arc::clone(&prepared_fallback_items)
    } else {
        prepared.unreplaced_fallback_items.shared()
    };
    if Arc::ptr_eq(&projection.items, &prepared_items)
        && Arc::ptr_eq(&projection.unreplaced_items, &prepared_unreplaced_items)
        && projection.substitutions.as_ref() == prepared.tool_history_substitutions.as_ref()
        && Arc::ptr_eq(&fallback_projection.items, &prepared_fallback_items)
        && Arc::ptr_eq(
            &fallback_projection.unreplaced_items,
            &prepared_unreplaced_fallback_items,
        )
        && fallback_projection.substitutions.as_ref()
            == prepared.fallback_tool_history_substitutions.as_ref()
    {
        return input;
    }

    let projected_items = projection.items;
    let projected_unreplaced_items = projection.unreplaced_items;
    let fallback_projected_items = fallback_projection.items;
    let fallback_projected_unreplaced_items = fallback_projection.unreplaced_items;

    let items = PreparedPromptItems::from_shared(Arc::clone(&projected_items));
    let unreplaced_items = if Arc::ptr_eq(&projected_unreplaced_items, &projected_items) {
        items.clone()
    } else {
        PreparedPromptItems::from_shared(Arc::clone(&projected_unreplaced_items))
    };
    let fallback_items = if Arc::ptr_eq(&fallback_projected_items, &projected_items) {
        items.clone()
    } else if Arc::ptr_eq(&fallback_projected_items, &projected_unreplaced_items) {
        unreplaced_items.clone()
    } else {
        PreparedPromptItems::from_shared(Arc::clone(&fallback_projected_items))
    };
    let unreplaced_fallback_items =
        if Arc::ptr_eq(&fallback_projected_unreplaced_items, &projected_items) {
            items.clone()
        } else if Arc::ptr_eq(
            &fallback_projected_unreplaced_items,
            &projected_unreplaced_items,
        ) {
            unreplaced_items.clone()
        } else if Arc::ptr_eq(
            &fallback_projected_unreplaced_items,
            &fallback_projected_items,
        ) {
            fallback_items.clone()
        } else {
            PreparedPromptItems::from_shared(Arc::clone(&fallback_projected_unreplaced_items))
        };

    prepared.items = items;
    prepared.unreplaced_items = unreplaced_items;
    prepared.tool_history_substitutions = projection.substitutions;
    prepared.fallback_items = fallback_items;
    prepared.unreplaced_fallback_items = unreplaced_fallback_items;
    prepared.fallback_tool_history_substitutions = fallback_projection.substitutions;
    let metadata = continuation
        .filter(|entry| entry.metadata_matches(prepared))
        .and_then(|entry| {
            let tail = prepared
                .items
                .as_slice()
                .get(entry.anchor.projection.items.len()..)?;
            // A new user turn reclassifies current-input attribution in the
            // prefix, even when its serialized bytes happen to be unchanged.
            if tail.iter().any(|item| {
                matches!(item, ResponseItem::Message { role, .. } if role == "user")
                    && is_user_turn_boundary(item)
            }) {
                return None;
            }
            let fingerprint = entry.fingerprint.as_ref()?.append(tail).ok()?;
            let provenance = if tail.is_empty() {
                entry.prompt_provenance.clone()
            } else {
                entry
                    .prompt_provenance
                    .with_appended_items(tail, &prepared.stable_context_manifest)
            };
            Some((provenance, fingerprint))
        });
    let mut prompt_provenance;
    if let Some((provenance, fingerprint)) = metadata {
        prompt_provenance = provenance;
        prepared.fingerprint = Some(fingerprint);
    } else {
        prompt_provenance = PromptProvenanceSidecar::from_assembled_items(
            prepared.items.as_slice(),
            &prepared.stable_context_manifest,
        );
        prepared.fingerprint = PreparedHistoryFingerprint::new(
            prepared.items.as_slice(),
            &prepared.stable_context_manifest,
            prepared.policy,
        )
        .ok();
    }
    prompt_provenance.inherit_tool_result_token_source(&prepared.prompt_provenance);
    prepared.prompt_provenance = prompt_provenance;
    input
}
