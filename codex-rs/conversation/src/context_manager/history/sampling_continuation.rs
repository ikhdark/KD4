//! Owns the reuse of measurements when a sampling prompt extends the previous one.

use std::sync::Arc;

use codex_protocol::models::ResponseItem;

use crate::context::PromptProvenanceSidecar;
use crate::context_manager::history::PreparedHistoryPolicy;
use crate::context_manager::history::PreparedHistoryProjection;
use crate::context_manager::history::PreparedPromptInput;
use crate::context_manager::history::is_user_turn_boundary;
use crate::context_manager::history::prepared_cache::PreparedHistoryFingerprint;
use crate::context_manager::history::prepared_cache::PreparedPromptItems;
use crate::stable_context::StableContextManifest;
use crate::tool_history::SamplingProjectionAnchor;
use crate::tool_history::ToolHistoryProjection;

/// Keep measurement state with the exact projection it describes. A verified
/// continuation can extend it without hashing or classifying the sent prefix.
#[derive(Clone, Debug)]
pub(in crate::context_manager::history) struct SamplingProjectionCacheEntry {
    pub(in crate::context_manager::history) anchor: SamplingProjectionAnchor,
    fingerprint: Option<PreparedHistoryFingerprint>,
    prompt_provenance: PromptProvenanceSidecar,
    stable_context_manifest: StableContextManifest,
    policy: PreparedHistoryPolicy,
}

impl SamplingProjectionCacheEntry {
    pub(super) fn new(anchor: SamplingProjectionAnchor, prepared: &PreparedHistoryProjection) -> Self {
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

pub(super) fn apply_tool_history_projection(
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
