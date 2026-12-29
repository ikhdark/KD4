//! Owns the reuse of measurements when a sampling prompt extends the previous one.

use std::sync::Arc;

use crate::context::PromptProvenanceSidecar;
use crate::context_manager::history::PreparedHistoryPolicy;
use crate::context_manager::history::PreparedHistoryProjection;
use crate::context_manager::history::PreparedPromptInput;
use crate::context_manager::history::is_user_turn_boundary;
use crate::context_manager::history::prepared_cache::PreparedPromptItems;
use crate::stable_context::StableContextManifest;
use crate::tool_history::SamplingProjectionAnchor;
use codex_protocol::models::ResponseItem;

/// Keep measurement state with the exact projection it describes. A verified
/// continuation can extend it without classifying the sent prefix.
#[derive(Clone, Debug)]
pub(in crate::context_manager::history) struct SamplingProjectionCacheEntry {
    pub(in crate::context_manager::history) anchor: SamplingProjectionAnchor,
    prompt_provenance: PromptProvenanceSidecar,
    stable_context_manifest: StableContextManifest,
    policy: PreparedHistoryPolicy,
}

impl SamplingProjectionCacheEntry {
    pub(super) fn new(anchor: SamplingProjectionAnchor, prepared: &PreparedHistoryProjection) -> Self {
        Self {
            anchor,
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
    projected: Arc<[ResponseItem]>,
    // Only supplied after project_continuation has proven
    // that this projection extends the anchor. Do not compare that prefix again.
    continuation: Option<&SamplingProjectionCacheEntry>,
) -> PreparedPromptInput {
    let prepared = &mut input.projection;
    if Arc::ptr_eq(&projected, &prepared.items.shared()) {
        return input;
    }

    prepared.items = PreparedPromptItems::from_shared(projected);
    let extended = continuation
        .filter(|entry| entry.metadata_matches(prepared))
        .and_then(|entry| {
            let tail = prepared
                .items
                .as_slice()
                .get(entry.anchor.projected_items.len()..)?;
            // A new user turn reclassifies current-input attribution in the
            // prefix, even when its serialized bytes happen to be unchanged.
            if tail.iter().any(|item| {
                matches!(item, ResponseItem::Message { role, .. } if role == "user")
                    && is_user_turn_boundary(item)
            }) {
                return None;
            }
            Some(if tail.is_empty() {
                entry.prompt_provenance.clone()
            } else {
                entry
                    .prompt_provenance
                    .with_appended_items(tail, &prepared.stable_context_manifest)
            })
        });
    let mut prompt_provenance = extended.unwrap_or_else(|| {
        PromptProvenanceSidecar::from_assembled_items(
            prepared.items.as_slice(),
            &prepared.stable_context_manifest,
        )
    });
    prompt_provenance.inherit_tool_result_token_source(&prepared.prompt_provenance);
    prepared.prompt_provenance = prompt_provenance;
    input
}
