use super::ContextManager;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use crate::stable_context::StableContextManifest;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use crate::context::PromptProvenanceSidecar;
use std::sync::Weak;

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
/// of copying the full prefix. The projection is flattened
/// once, on demand, when a transport-facing caller asks for a shared slice.
#[derive(Clone, Debug)]
pub(super) struct PreparedPromptItems(Arc<PreparedPromptItemsInner>);

impl PreparedPromptItems {
    pub(super) fn from_shared(items: Arc<[ResponseItem]>) -> Self {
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
                ResponseItem::FunctionCall { .. }
                | ResponseItem::CustomToolCall { .. }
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
                // User boundaries still require full preparation.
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
        let items = entry.prepared.items.appended(Arc::clone(&append));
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
                items,
                stable_context_manifest: entry.prepared.stable_context_manifest,
                prompt_provenance,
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
    pub(super) supports_images: bool,
    pub(super) pressure_reasoning_retirement: bool,
}

// Cache the prepared projection without pinning the canonical transcript or ledger.
#[derive(Clone, Debug)]
pub(super) struct PreparedHistoryProjection {
    pub(super) items: PreparedPromptItems,
    pub(super) stable_context_manifest: StableContextManifest,
    pub(super) prompt_provenance: PromptProvenanceSidecar,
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
