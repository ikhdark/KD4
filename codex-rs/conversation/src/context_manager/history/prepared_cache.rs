use super::ContextManager;
use super::prepared_prompt::SharedPromptProjections;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use crate::stable_context::StableContextManifest;
use crate::stable_context::StableContextTarget;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use crate::context::PromptProvenanceSidecar;
use crate::tool_history::ToolHistorySubstitution;
use std::sync::Weak;

const PREPARED_HISTORY_HASH_DOMAIN: &[u8] = b"codex.pending-turn.prepared-history.v8";

#[derive(Debug)]
struct PreparedPromptItemsAppend {
    prefix: PreparedPromptItems,
    suffix: Arc<[ResponseItem]>,
}

#[derive(Debug)]
struct PreparedPromptItemsInner {
    // This node relinquishes the chunks after creating its flat array.
    source: StdMutex<Option<PreparedPromptItemsAppend>>,
    len: usize,
    flattened: OnceLock<Arc<[ResponseItem]>>,
}

/// Persistent prompt items. Safe history appends add one shared suffix instead
/// of copying every prepared projection's full prefix. A projection is flattened
/// once, on demand, when a transport-facing caller asks for a shared slice.
#[derive(Clone, Debug)]
pub(super) struct PreparedPromptItems(Arc<PreparedPromptItemsInner>);

impl PreparedPromptItems {
    fn from_shared(items: Arc<[ResponseItem]>) -> Self {
        Self(Arc::new(PreparedPromptItemsInner {
            len: items.len(),
            source: StdMutex::new(None),
            flattened: OnceLock::from(items),
        }))
    }

    fn appended(&self, suffix: Arc<[ResponseItem]>) -> Self {
        if suffix.is_empty() {
            return self.clone();
        }
        Self(Arc::new(PreparedPromptItemsInner {
            len: self.0.len.saturating_add(suffix.len()),
            source: StdMutex::new(Some(PreparedPromptItemsAppend {
                prefix: self.clone(),
                suffix,
            })),
            flattened: OnceLock::new(),
        }))
    }

    pub(super) fn shared(&self) -> Arc<[ResponseItem]> {
        Arc::clone(self.flattened())
    }

    fn flattened(&self) -> &Arc<[ResponseItem]> {
        self.0.flattened.get_or_init(|| {
            let mut chunks = Vec::new();
            self.collect_prefix_chunks(self.0.len, &mut chunks);

            let mut flattened = Vec::with_capacity(self.0.len);
            for (chunk, len) in chunks {
                flattened.extend_from_slice(&chunk[..len]);
            }
            let flattened = flattened.into();
            // No fallible work remains before OnceLock publishes the array.
            // A traversal that sees the emptied slot waits for publication;
            // it never holds the source lock while visiting a prefix.
            self.0.source.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            flattened
        })
    }

    fn collect_prefix_chunks(&self, len: usize, chunks: &mut Vec<(Arc<[ResponseItem]>, usize)>) {
        let mut current = self.clone();
        let mut remaining = len.min(self.0.len);
        let mut reversed = Vec::new();
        while remaining > 0 {
            let next = {
                if let Some(items) = current.0.flattened.get() {
                    reversed.push((Arc::clone(items), remaining));
                    break;
                }
                let source = current.0.source.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(appended) = source.as_ref() else {
                    drop(source);
                    reversed.push((Arc::clone(current.0.flattened.wait()), remaining));
                    break;
                };
                let suffix_len = remaining.saturating_sub(appended.prefix.0.len);
                if suffix_len > 0 {
                    reversed.push((Arc::clone(&appended.suffix), suffix_len));
                }
                remaining = remaining.min(appended.prefix.0.len);
                appended.prefix.clone()
            };
            current = next;
        }
        chunks.extend(reversed.into_iter().rev());
    }

    pub(super) fn as_slice(&self) -> &[ResponseItem] {
        self.flattened().as_ref()
    }

    fn shares_storage_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

}

/// The four projections of one prepared history. Those that share storage keep
/// sharing it through every change, so that each array is flattened and sent once.
#[derive(Clone, Debug)]
pub(super) struct PreparedItemSet {
    pub(super) items: PreparedPromptItems,
    pub(super) fallback_items: PreparedPromptItems,
    unreplaced_items: PreparedPromptItems,
    unreplaced_fallback_items: PreparedPromptItems,
}

impl PreparedItemSet {
    pub(super) fn from_shared(projections: &SharedPromptProjections) -> Self {
        let [items, fallback_items, unreplaced_items, unreplaced_fallback_items] = projections;
        Self::map_distinct(
            [items, fallback_items, unreplaced_items, unreplaced_fallback_items],
            Arc::ptr_eq,
            |items| PreparedPromptItems::from_shared(Arc::clone(items)),
        )
    }

    fn appended(&self, suffix: &Arc<[ResponseItem]>) -> Self {
        let Self { items, fallback_items, unreplaced_items, unreplaced_fallback_items } = self;
        Self::map_distinct(
            [items, fallback_items, unreplaced_items, unreplaced_fallback_items],
            PreparedPromptItems::shares_storage_with,
            |items| items.appended(Arc::clone(suffix)),
        )
    }

    /// The projections in `Prompt` input order. Equal storage gives equal pointers.
    pub(super) fn shared_projections(&self) -> SharedPromptProjections {
        let Self { items, fallback_items, unreplaced_items, unreplaced_fallback_items } = self;
        [items, fallback_items, unreplaced_items, unreplaced_fallback_items]
            .map(PreparedPromptItems::shared)
    }

    fn map_distinct<T>(
        [items, fallback, unreplaced, unreplaced_fallback]: [&T; 4],
        same: impl Fn(&T, &T) -> bool,
        build: impl Fn(&T) -> PreparedPromptItems,
    ) -> Self {
        let new_items = build(items);
        let new_fallback = if same(fallback, items) {
            new_items.clone()
        } else {
            build(fallback)
        };
        let new_unreplaced = if same(unreplaced, items) {
            new_items.clone()
        } else if same(unreplaced, fallback) {
            new_fallback.clone()
        } else {
            build(unreplaced)
        };
        let new_unreplaced_fallback = if same(unreplaced_fallback, items) {
            new_items.clone()
        } else if same(unreplaced_fallback, fallback) {
            new_fallback.clone()
        } else if same(unreplaced_fallback, unreplaced) {
            new_unreplaced.clone()
        } else {
            build(unreplaced_fallback)
        };
        Self {
            items: new_items,
            fallback_items: new_fallback,
            unreplaced_items: new_unreplaced,
            unreplaced_fallback_items: new_unreplaced_fallback,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct PreparedHistoryFingerprint {
    hasher: Sha256,
    pub(super) digest: [u8; 32],
}

impl PreparedHistoryFingerprint {
    pub(super) fn new(
        items: &[ResponseItem],
        manifest: &StableContextManifest,
        policy: PreparedHistoryPolicy,
    ) -> serde_json::Result<Self> {
        let mut hasher = Sha256::new();
        hasher.update(PREPARED_HISTORY_HASH_DOMAIN);
        hasher.update(policy.version.to_be_bytes());
        hasher.update([u8::from(policy.supports_images)]);
        hasher.update([match policy.stable_context_target {
            StableContextTarget::Sampling => 1,
            StableContextTarget::FailOpen => 0,
        }]);
        // Keep disabled-policy fingerprints compatible with pre-feature history.
        if policy.pressure_reasoning_retirement {
            hasher.update(b"pressure_reasoning_retirement");
        }
        hasher.update(manifest.fingerprint());
        Self::with_items(hasher, items)
    }

    pub(super) fn append(&self, items: &[ResponseItem]) -> serde_json::Result<Self> {
        Self::with_items(self.hasher.clone(), items)
    }

    fn with_items(mut hasher: Sha256, items: &[ResponseItem]) -> serde_json::Result<Self> {
        hash_prepared_history_items(&mut hasher, items)?;
        let digest = hasher.clone().finalize().into();
        Ok(Self {
            hasher,
            digest,
        })
    }
}

fn hash_prepared_history_items(
    hasher: &mut Sha256,
    items: &[ResponseItem],
) -> serde_json::Result<()> {
    let mut encoded = Vec::new();
    for item in items {
        // Turn IDs are rollout bookkeeping, not model-visible history. Normalize
        // them out so reconstruction and compaction do not churn an otherwise
        // unchanged prompt prefix.
        encoded.clear();
        item.serialize_without_internal_chat_message_metadata_passthrough(
            &mut serde_json::Serializer::new(&mut encoded),
        )?;
        hasher.update((encoded.len() as u64).to_be_bytes());
        hasher.update(&encoded);
    }
    Ok(())
}

/// Tracks only pairing identities while outputs arrive. Raw history already
/// owns the suffix payloads; materialize the suffix once it is complete.
#[derive(Clone, Debug)]
pub(super) struct PendingPreparedAppend {
    start: usize,
    calls: [HashMap<String, bool>; 3],
    unmatched: usize,
}

impl PendingPreparedAppend {
    fn new(start: usize) -> Self {
        Self {
            start,
            calls: Default::default(),
            unmatched: 0,
        }
    }

    fn extend(&mut self, items: &[ResponseItem], policy: PreparedHistoryPolicy) -> Option<()> {
        for item in items {
            match item {
                ResponseItem::Reasoning { .. } | ResponseItem::AdditionalTools { .. } => {}
                ResponseItem::Message { role, content, .. }
                    if role == "assistant"
                        && content.iter().all(|content| {
                            matches!(content, ContentItem::InputText { .. } | ContentItem::OutputText { .. })
                        }) => {}
                ResponseItem::FunctionCall { name, namespace, .. }
                    if namespace.is_some() || name != "update_plan"
                        // Sampling preserves earlier plan receipts.
                        || policy.stable_context_target == StableContextTarget::Sampling => {}
                ResponseItem::CustomToolCall { .. }
                | ResponseItem::ToolSearchCall { .. }
                | ResponseItem::ToolSearchOutput { .. } => {}
                ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. } => {
                    if !policy.supports_images
                        && matches!(
                            &output.body,
                            FunctionCallOutputBody::ContentItems(content)
                                if content.iter().any(|item| matches!(
                                    item,
                                    FunctionCallOutputContentItem::InputImage { .. }
                                ))
                        )
                    {
                        return None;
                    }
                }
                // User boundaries and legacy shell ID repair still require full preparation.
                _ => return None,
            }
            if let Some((kind, is_call, id)) = crate::tool_occurrence::identity(item) {
                let calls = self.calls.get_mut(usize::from(kind))?;
                if is_call {
                    if calls.insert(id.to_owned(), false).is_some() {
                        return None;
                    }
                    self.unmatched += 1;
                } else {
                    let closed = calls.get_mut(id)?;
                    if *closed {
                        return None;
                    }
                    *closed = true;
                    self.unmatched -= 1;
                }
            }
        }
        Some(())
    }
}

impl ContextManager {
    pub(super) fn advance_prepared_history_for_append(
        &self,
        append_start: usize,
        previous_revision: u64,
        prepared_append: Option<(PreparedHistoryCacheEntry, PreparedAppendSource)>,
    ) -> Option<PreparedHistoryPolicy> {
        let Some((mut entry, pre_append_source)) = prepared_append else {
            *self
                .prepared_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return None;
        };
        if entry.projection_revision != previous_revision {
            return None;
        }
        let mut pending = match (pre_append_source, entry.pending_append.take()) {
            (PreparedAppendSource::Prepared, None) => PendingPreparedAppend::new(append_start),
            (PreparedAppendSource::Pending, Some(pending)) => pending,
            _ => return None,
        };
        pending.extend(&self.items[append_start..], entry.prepared.policy)?;
        if pending.unmatched != 0 {
            // The prepared prefix has not changed. Carry its estimates forward
            // while the unfinished suffix uses its own hypothetical namespace.
            let preserved_policy = entry.prepared.policy;
            entry.projection_revision = self.projection_revision;
            entry.pending_source_items = Some(Arc::downgrade(&self.items));
            entry.pending_append = Some(pending);
            *self
                .prepared_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(entry);
            return Some(preserved_policy);
        }
        let append = Arc::<[ResponseItem]>::from(&self.items[pending.start..]);
        let item_set = entry.prepared.item_set.appended(&append);
        let fingerprint = entry.prepared.fingerprint.as_ref()?.append(&append).ok()?;
        let preserved_policy = entry.prepared.policy;
        let mut prompt_provenance = entry
            .prepared
            .prompt_provenance
            .with_appended_items(&append, &entry.prepared.stable_context_manifest);
        prompt_provenance.set_tool_result_token_source(
            Arc::downgrade(&self.items), Arc::clone(&self.tool_result_token_counts),
        );
        *self
            .prepared_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PreparedHistoryCacheEntry {
            source_items: Arc::downgrade(&self.items),
            projection_revision: self.projection_revision,
            prepared: PreparedHistoryProjection {
                item_set,
                tool_history_substitutions: entry.prepared.tool_history_substitutions,
                fallback_tool_history_substitutions: entry
                    .prepared
                    .fallback_tool_history_substitutions,
                stable_context_manifest: entry.prepared.stable_context_manifest,
                prompt_provenance,
                fingerprint: Some(fingerprint),
                // The append fast path never accepts a user message.
                omitted_restored_user_images: entry.prepared.omitted_restored_user_images,
                policy: entry.prepared.policy,
            },
            append_safe: true,
            pending_source_items: None,
            pending_append: None,
        });
        Some(preserved_policy)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparedHistoryPolicy {
    pub(super) version: u16,
    pub(super) supports_images: bool,
    pub(super) stable_context_target: StableContextTarget,
    pub(super) pressure_reasoning_retirement: bool,
}

// Cache the prepared projection without pinning the canonical transcript or ledger.
#[derive(Clone, Debug)]
pub(super) struct PreparedHistoryProjection {
    pub(super) item_set: PreparedItemSet,
    pub(super) tool_history_substitutions: Arc<[ToolHistorySubstitution]>,
    pub(super) fallback_tool_history_substitutions: Arc<[ToolHistorySubstitution]>,
    pub(super) stable_context_manifest: StableContextManifest,
    pub(super) prompt_provenance: PromptProvenanceSidecar,
    pub(super) fingerprint: Option<PreparedHistoryFingerprint>,
    pub(super) omitted_restored_user_images: bool,
    pub(super) policy: PreparedHistoryPolicy,
}

#[derive(Clone, Debug)]
pub(super) struct PreparedHistoryCacheEntry {
    pub(super) source_items: Weak<Vec<ResponseItem>>,
    pub(super) projection_revision: u64,
    pub(super) prepared: PreparedHistoryProjection,
    pub(super) append_safe: bool,
    pub(super) pending_source_items: Option<Weak<Vec<ResponseItem>>>,
    pub(super) pending_append: Option<PendingPreparedAppend>,
}

#[derive(Clone, Copy)]
pub(super) enum PreparedAppendSource {
    Prepared,
    Pending,
}
