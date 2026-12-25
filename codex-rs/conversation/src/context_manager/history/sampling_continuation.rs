//! Owns the reuse of measurements when a sampling prompt extends the previous one.

use std::sync::Arc;

use codex_protocol::models::ResponseItem;

use crate::context::PromptProvenanceSidecar;
use crate::context_manager::history::PreparedHistoryPolicy;
use crate::context_manager::history::PreparedHistoryProjection;
use crate::context_manager::history::PreparedPromptInput;
use crate::context_manager::history::is_user_turn_boundary;
use crate::context_manager::history::prepared_cache::PreparedHistoryFingerprint;
use crate::context_manager::history::prepared_cache::PreparedItemSet;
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
    let projected = [
        projection.items,
        fallback_projection.items,
        projection.unreplaced_items,
        fallback_projection.unreplaced_items,
    ];
    if projected.iter().zip(&prepared.item_set.shared_projections())
        .all(|(projected, prepared)| Arc::ptr_eq(projected, prepared))
        && projection.substitutions.as_ref() == prepared.tool_history_substitutions.as_ref()
        && fallback_projection.substitutions.as_ref()
            == prepared.fallback_tool_history_substitutions.as_ref()
    {
        return input;
    }

    prepared.item_set = PreparedItemSet::from_shared(&projected);
    prepared.tool_history_substitutions = projection.substitutions;
    prepared.fallback_tool_history_substitutions = fallback_projection.substitutions;
    let metadata = continuation
        .filter(|entry| entry.metadata_matches(prepared))
        .and_then(|entry| {
            let tail = prepared
                .item_set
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
            prepared.item_set.items.as_slice(),
            &prepared.stable_context_manifest,
        );
        prepared.fingerprint = PreparedHistoryFingerprint::new(
            prepared.item_set.items.as_slice(),
            &prepared.stable_context_manifest,
            prepared.policy,
        )
        .ok();
    }
    prompt_provenance.inherit_tool_result_token_source(&prepared.prompt_provenance);
    prepared.prompt_provenance = prompt_provenance;
    input
}
