use super::ContextManager;
use super::is_user_turn_boundary;
use super::SamplingHistoryExtent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ReasoningGenerationItem;
use crate::context_manager::turn_advice::is_turn_local_advice;
use crate::tool_history::ModelGenerationId;
use crate::tool_history::PressureRetirementTrigger;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashSet;
use std::sync::Arc;

/// Newest generations that a context-pressure retirement keeps as the active
/// working set: the outputs they first consumed stay inline, and their reasoning
/// stays in the sampling projection. Failed-summary retirement keeps fewer
/// outputs inline but writes the same checkpoint, so its reasoning keeps this
/// window too.
pub const CONTEXT_PRESSURE_KEPT_GENERATIONS: usize = 3;
const MAX_REASONING_RECEIPTS_PER_CHECKPOINT: usize = 128;

impl ContextManager {
    /// Whether a prepared retirement still describes this live history and ledger.
    pub fn matches_retirement_source(&self, source: &Self) -> bool {
        self.history_version == source.history_version
            && self.projection_revision == source.projection_revision
            && self.pressure_reasoning_retirement == source.pressure_reasoning_retirement
            && Arc::ptr_eq(&self.items, &source.items)
            && Arc::ptr_eq(&self.tool_history, &source.tool_history)
            && Arc::ptr_eq(&self.completed_reasoning_generations, &source.completed_reasoning_generations)
            && self.token_info == source.token_info
            && self.acknowledged_model_end == source.acknowledged_model_end
            && self.forced_context_floor == source.forced_context_floor
    }

    /// Prepare evidence only after all required output items have committed.
    /// A stale extent cannot bind provider reasoning across a history rewrite.
    pub fn completed_reasoning_generation(
        &self,
        generation: &ModelGenerationId,
        sent: SamplingHistoryExtent,
    ) -> Option<ReasoningGenerationItem> {
        if sent.history_version != self.history_version {
            return None;
        }
        let record = ReasoningGenerationItem {
            turn_id: generation.turn_id.clone(),
            generation: generation.ordinal,
            start: sent.item_count,
            end: self.items.len(),
            reasoning_sha256: reasoning_span_digest(&self.items, sent.item_count, self.items.len())?,
        };
        self.can_add_reasoning_generation(&record).then_some(record)
    }

    fn can_add_reasoning_generation(&self, record: &ReasoningGenerationItem) -> bool {
        let generations = &self.completed_reasoning_generations;
        !record.turn_id.is_empty()
            && generations.back().is_none_or(|last| record.start >= last.end)
            && !generations.iter().rev().take_while(|last| last.turn_id == record.turn_id)
                .any(|last| last.generation >= record.generation)
    }

    pub fn note_reasoning_generation(&mut self, record: ReasoningGenerationItem) -> bool {
        if !self.can_add_reasoning_generation(&record)
            || reasoning_span_digest(&self.items, record.start, record.end).as_deref()
                != Some(record.reasoning_sha256.as_str())
        {
            return false;
        }
        let generations = Arc::make_mut(&mut self.completed_reasoning_generations);
        generations.push_back(record);
        // Empty spans still count toward the working set, but do not need to
        // survive after they age out of it. Nonempty spans are bounded by history.
        let old = generations.len().saturating_sub(CONTEXT_PRESSURE_KEPT_GENERATIONS);
        if old > 0 && let Some(index) = generations.iter().take(old).position(|entry| entry.start == entry.end) {
            generations.remove(index);
        }
        true
    }

    pub fn reasoning_generations(&self) -> Vec<ReasoningGenerationItem> {
        self.completed_reasoning_generations.iter().cloned().collect()
    }

    /// Add position- and content-bound retirement receipts to the existing
    /// checkpoint evidence. Do not emit new receipts for unqualified history.
    pub fn reasoning_retirement_evidence(&self, mut lifecycle: serde_json::Value) -> serde_json::Value {
        if !self.pressure_reasoning_retirement {
            return lifecycle;
        }
        let eligible = self.completed_reasoning_generations.len()
            .saturating_sub(CONTEXT_PRESSURE_KEPT_GENERATIONS);
        if eligible == 0 {
            return lifecycle;
        }
        let already_retired = retired_reasoning_indices(&self.items);
        let receipts = self.completed_reasoning_generations.iter().take(eligible)
            .flat_map(|entry| entry.start..entry.end)
            .filter(|index| !already_retired.contains(index))
            .filter_map(|index| {
                let fingerprint = reasoning_fingerprint(self.items.get(index)?)?;
                Some((index, fingerprint))
            })
            .take(MAX_REASONING_RECEIPTS_PER_CHECKPOINT)
            .collect::<Vec<_>>();
        if !receipts.is_empty() {
            if lifecycle.is_null() {
                lifecycle = serde_json::Value::Object(Default::default());
            }
            if let Some(lifecycle) = lifecycle.as_object_mut() {
                lifecycle.insert("retired_reasoning".into(), serde_json::json!(receipts));
            }
        }
        lifecycle
    }

    /// See [`crate::tool_history::ToolHistoryState::pressure_retirement_selection`].
    pub fn pressure_retirement_selection(
        &self,
        keep_generations: usize,
        target_tokens: u64,
    ) -> (Vec<String>, u64) {
        self.tool_history.pressure_retirement_selection(
            self.items.as_slice(),
            keep_generations,
            target_tokens,
        )
    }

    pub fn pressure_retirement_decision(
        &self,
        keep_generations: usize,
        target_tokens: u64,
    ) -> (Vec<String>, u64, serde_json::Value) {
        self.tool_history.pressure_retirement_decision(
            self.items.as_slice(), keep_generations, target_tokens, true,
        )
    }

    /// A later cut that saves at least `target_tokens`; the caller must still
    /// qualify the exact checkpoint against both limits and price it.
    pub fn pressure_retirement_suffix(
        &self,
        keep_generations: usize,
        target_tokens: u64,
    ) -> (Vec<String>, u64, serde_json::Value) {
        self.tool_history.pressure_retirement_suffix(
            self.items.as_slice(), keep_generations, target_tokens,
        )
    }

    /// The checkpoint that retires these outputs, with the index of what they showed.
    pub fn pressure_retirement_checkpoint(
        &self,
        call_ids: &[String],
        trigger: PressureRetirementTrigger,
        lifecycle: serde_json::Value,
    ) -> ResponseItem {
        let index = self.tool_history.retired_output_index(self.items.as_slice(), call_ids);
        crate::tool_history::pressure_retirement_checkpoint(call_ids, trigger, lifecycle, Some(index))
    }

    /// See [`crate::tool_history::returned_output_share`].
    pub fn returned_output_share(&self) -> Option<f64> {
        crate::tool_history::returned_output_share(self.items.as_slice())
    }
}

fn is_resolved_reasoning(
    index: usize,
    item: &ResponseItem,
    last_instruction_boundary: Option<usize>,
) -> bool {
    last_instruction_boundary.is_some_and(|boundary| index < boundary)
        && (matches!(item, ResponseItem::Reasoning { .. }) || is_turn_local_advice(item))
}

pub(super) fn evict_resolved_reasoning(items: &mut Vec<ResponseItem>) {
    let last_instruction_boundary = items.iter().rposition(is_user_turn_boundary);
    let mut index = 0usize;
    items.retain(|item| {
        let retain = !is_resolved_reasoning(index, item, last_instruction_boundary);
        index = index.saturating_add(1);
        retain
    });
}

fn reasoning_fingerprint(item: &ResponseItem) -> Option<String> {
    if !matches!(item, ResponseItem::Reasoning { .. }) {
        return None;
    }
    let mut sha = Sha256::new();
    serde_json::to_writer(crate::digest_writer::DigestWriter(&mut sha), item).ok()?;
    Some(hex::encode(sha.finalize()))
}

pub(super) fn reasoning_span_digest(items: &[ResponseItem], start: usize, end: usize) -> Option<String> {
    let mut sha = Sha256::new();
    sha.update(b"kd4.reasoning-generation.v1");
    for (offset, item) in items.get(start..end)?.iter().enumerate() {
        if matches!(item, ResponseItem::Reasoning { .. }) {
            sha.update((offset as u64).to_be_bytes());
            let fingerprint = reasoning_fingerprint(item)?;
            sha.update(fingerprint.as_bytes());
        }
    }
    Some(hex::encode(sha.finalize()))
}

/// Checkpoints are native durable receipts, not hints inferred from neighboring
/// model items. A stale, shifted, or legacy proof cannot evict an item.
pub(super) fn retired_reasoning_indices(items: &[ResponseItem]) -> HashSet<usize> {
    let mut retired = HashSet::new();
    for (checkpoint, item) in items.iter().enumerate() {
        let ResponseItem::Message { role, content, .. } = item else { continue };
        if role != "developer" {
            continue;
        }
        let [ContentItem::InputText { text }] = content.as_slice() else { continue };
        if !text.contains("\"retired_reasoning\"") {
            continue;
        }
        let Some(proofs) = crate::tool_history::pressure_reasoning_receipts(text) else { continue };
        for proof in proofs.iter().take(MAX_REASONING_RECEIPTS_PER_CHECKPOINT) {
            let Some(index) = proof.get(0).and_then(serde_json::Value::as_u64)
                .and_then(|i| usize::try_from(i).ok())
                .filter(|&i| i < checkpoint && !retired.contains(&i)) else { continue };
            let Some(expected) = proof.get(1).and_then(serde_json::Value::as_str)
                .filter(|hash| hash.len() == 64) else { continue };
            if reasoning_fingerprint(&items[index]).as_deref() == Some(expected) {
                retired.insert(index);
            }
        }
    }
    retired
}
