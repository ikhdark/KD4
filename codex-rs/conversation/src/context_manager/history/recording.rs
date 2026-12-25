//! Admission of new items: truncation and the append transaction over the caches.

use super::ContextManager;
use super::is_api_message;
use super::PreparedAppendSource;
use super::weak_ptr_eq_arc;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::truncate_function_output_items_with_policy;
use codex_utils_output_truncation::truncate_text;
use codex_utils_output_truncation::TruncationPolicy;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use crate::context_manager::history::tool_call_class::ToolCallClassification;

const NARROWER_SELECTION_NEEDED: &str =
    "Exact selection exceeds the current delivery budget; request a narrower selection.";

impl ContextManager {
    /// `items` is ordered from oldest to newest.
    pub fn record_items<I>(&mut self, items: I, policy: TruncationPolicy)
    where
        I: IntoIterator,
        I::Item: std::ops::Deref<Target = ResponseItem>,
    {
        if Arc::strong_count(&self.tool_call_classes) > 1 {
            let index = self.tool_call_classes.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            self.tool_call_classes = Arc::new(StdMutex::new(index));
        }
        let index_slot = Arc::get_mut(&mut self.tool_call_classes)
            .unwrap_or_else(|| unreachable!("classification index was detached before the append"))
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Do not publish a partial index if the input iterator unwinds before
        // committing the batch. Apply the same ordering as separate appends.
        let mut index = std::mem::take(index_slot);
        index.refresh(&self.items);
        let appended = items
            .into_iter()
            .filter_map(|item| {
                let item = item.deref();
                if !is_api_message(item) {
                    return None;
                }
                let class = index.observe(item);
                Some(Self::process_classified_item(item, policy, class))
            })
            .collect::<Vec<_>>();
        if appended.is_empty() {
            *index_slot = index;
            return;
        }
        // User messages extend the same provider prefix. Only destructive
        // history changes (compaction, rollback, replacement) reset the anchor.
        // Clones may prepare the same snapshot together, but a divergent append
        // must not reuse another branch's positional estimates or consume its cache.
        if Arc::strong_count(&self.prepared_history) > 1 {
            let cache = self
                .prepared_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            self.prepared_history = Arc::new(StdMutex::new(cache));
        }
        if Arc::strong_count(&self.item_token_estimates) > 1 {
            let estimates = self
                .item_token_estimates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            self.item_token_estimates = Arc::new(StdMutex::new(estimates));
        }
        let prepared_append = {
            let mut cache = self
                .prepared_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let source = cache.as_ref().filter(|entry| entry.append_safe).and_then(|entry| {
                if weak_ptr_eq_arc(&entry.source_items, &self.items) {
                    Some(PreparedAppendSource::Prepared)
                } else if entry
                    .pending_source_items
                    .as_ref()
                    .is_some_and(|source| weak_ptr_eq_arc(source, &self.items))
                {
                    Some(PreparedAppendSource::Pending)
                } else {
                    None
                }
            });
            source.and_then(|source| {
                cache.take().map(|mut entry| {
                    // `Arc::make_mut` dissociates weak pointers by moving the Arc
                    // allocation. Drop cache-owned identities first so a unique raw
                    // history allocation can be extended in place.
                    entry.source_items = Weak::new();
                    entry.pending_source_items = None;
                    (entry, source)
                })
            })
        };
        if let Some(cache) = Arc::get_mut(&mut self.hypothetical_sampling_estimate) {
            *cache.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        } else {
            self.hypothetical_sampling_estimate = Default::default();
        }
        // The cache is keyed to a complete transcript, so it cannot extend
        // across appends. Leave older snapshots' slots alone.
        index.source = Weak::new();
        // Two writable snapshots can append different items at the same raw
        // position. A reader can only contribute counts for the shared prefix.
        if Arc::strong_count(&self.items) > 1 {
            let counts = self.tool_result_token_counts.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            self.tool_result_token_counts = Arc::new(StdMutex::new(counts));
        }
        let append_start = self.items.len();
        Arc::make_mut(&mut self.items).extend(appended);
        index.source = Arc::downgrade(&self.items);
        *index_slot = index;
        let previous_revision = self.projection_revision;
        self.projection_revision = self.projection_revision.saturating_add(1);
        let preserved_policy = self.advance_prepared_history_for_append(
            append_start,
            previous_revision,
            prepared_append,
        );
        self.advance_item_token_estimates_for_append(
            previous_revision,
            preserved_policy,
        );
    }

    pub fn process_item(
        &self,
        item: &ResponseItem,
        policy: TruncationPolicy,
    ) -> ResponseItem {
        let class = if is_classified_tool_output(item) {
            let mut index = self.tool_call_classes.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            index.refresh(&self.items);
            index.output_class(item)
        } else {
            ToolCallClassification::default()
        };
        Self::process_classified_item(item, policy, class)
    }

    fn process_classified_item(
        item: &ResponseItem,
        policy: TruncationPolicy,
        class: ToolCallClassification,
    ) -> ResponseItem {
        let truncate_output = |output: &FunctionCallOutputPayload| {
            let bounded = truncate_function_output_payload(output, policy);
            if !class.exact_read || bounded == *output {
                return bounded;
            }
            // A legacy/resumed packet may face a smaller policy than its owner
            // used. Invalidate its exact-delivery claims instead of cutting its
            // selected bytes while retaining complete=true and the old range.
            let mut notice = serde_json::json!({
                "complete":false, "delivered_selection_complete":false,
                "error":NARROWER_SELECTION_NEEDED,
            });
            if let FunctionCallOutputBody::Text(text) = &output.body
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
            {
                for key in ["artifact_id", "source_sha256", "canonical_sha256"] {
                    if let Some(value) = value[key].as_str().filter(|value| value.len() <= 128) {
                        notice[key] = value.into();
                    }
                }
            }
            FunctionCallOutputPayload {
                // A too-small policy cannot carry the normal envelope. Never
                // cut serialized JSON and leave it looking like exact evidence.
                body: FunctionCallOutputBody::Text({
                    let text = notice.to_string();
                    if text.len() <= policy.byte_budget() {
                        text
                    } else if policy.byte_budget() >= 18 {
                        "{\"complete\":false}".into()
                    } else if policy.byte_budget() >= 2 {
                        "{}".into()
                    } else if policy.byte_budget() == 1 {
                        "0".into()
                    } else {
                        String::new()
                    }
                }),
                success: Some(false),
            }
        };
        if class.code_mode_budget {
            // The cell owner has already enforced its tokenizer-based budget.
            return item.clone();
        }
        match item {
            ResponseItem::FunctionCallOutput {
                id,
                call_id,
                output,
                internal_chat_message_metadata_passthrough: metadata,
            } => ResponseItem::FunctionCallOutput {
                id: id.clone(),
                call_id: call_id.clone(),
                output: truncate_output(output),
                internal_chat_message_metadata_passthrough: metadata.clone(),
            },
            ResponseItem::CustomToolCallOutput {
                id,
                call_id,
                name,
                output,
                internal_chat_message_metadata_passthrough: metadata,
            } => ResponseItem::CustomToolCallOutput {
                id: id.clone(),
                call_id: call_id.clone(),
                name: name.clone(),
                output: truncate_output(output),
                internal_chat_message_metadata_passthrough: metadata.clone(),
            },
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::Message { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::Other => item.clone(),
        }
    }
}

fn is_classified_tool_output(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
    )
}

pub fn truncate_function_output_payload(
    output: &FunctionCallOutputPayload,
    policy: TruncationPolicy,
) -> FunctionCallOutputPayload {
    let body = match &output.body {
        FunctionCallOutputBody::Text(content) => {
            FunctionCallOutputBody::Text(truncate_text(content, policy))
        }
        FunctionCallOutputBody::ContentItems(items) => FunctionCallOutputBody::ContentItems(
            truncate_function_output_items_with_policy(items, policy),
        ),
    };

    FunctionCallOutputPayload {
        body,
        success: output.success,
    }
}
