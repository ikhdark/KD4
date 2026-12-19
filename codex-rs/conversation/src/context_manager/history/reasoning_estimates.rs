//! Price retained reasoning from the response that produced it, not the
//! provider's opaque encrypted envelope. This estimates replay cost; it is
//! neither a measurement of input usage nor a change to the usage ledger.

use super::ContextManager;
use super::SamplingReplaySnapshot;
use crate::context_manager::estimates::estimate_item_token_count;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ReasoningGenerationItem;
use codex_protocol::protocol::TokenUsage;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub(super) struct ReasoningEstimates(Arc<HashMap<[u8; 32], i64>>);

// Provider formatting may strip an item ID. Bind the estimate to the actual
// replay payload instead, without keeping another copy of the ciphertext.
fn key(item: &ResponseItem) -> Option<[u8; 32]> {
    match item {
        ResponseItem::Reasoning {
            encrypted_content: Some(content),
            ..
        } if !content.is_empty() => Some(Sha256::digest(content.as_bytes()).into()),
        _ => None,
    }
}

// A response aggregate cannot identify individual costs when only part
// of a multi-item response survives a projection.
fn single_reasoning_key(response: &[ResponseItem]) -> Option<[u8; 32]> {
    let mut reasoning = response
        .iter()
        .filter(|item| matches!(item, ResponseItem::Reasoning { .. }));
    let digest = key(reasoning.next()?)?;
    reasoning.next().is_none().then_some(digest)
}

impl ReasoningEstimates {
    pub(super) fn observe(&mut self, response: &[ResponseItem], usage: &TokenUsage) {
        let Some(tokens) = usage.known_reasoning_output().filter(|tokens| *tokens > 0) else {
            return;
        };
        if usage
            .coverage
            .as_ref()
            .is_none_or(|coverage| coverage.receipts != 1)
            || usage.known_visible_output().is_none()
        {
            return;
        }
        if let Some(digest) = single_reasoning_key(response) {
            Arc::make_mut(&mut self.0)
                .entry(digest)
                .and_modify(|prior| *prior = (*prior).max(tokens))
                .or_insert(tokens);
        }
    }

    pub(super) fn retain_history(&mut self, items: &[ResponseItem]) {
        if !self.0.is_empty() {
            self.0 = Arc::new(
                items
                    .iter()
                    .filter_map(key)
                    .filter_map(|digest| self.0.get(&digest).map(|tokens| (digest, *tokens)))
                    .collect(),
            );
        }
    }

    fn estimate(&self, item: &ResponseItem) -> i64 {
        if !self.0.is_empty()
            && let Some(digest) = key(item)
            && let Some(tokens) = self.0.get(&digest)
        {
            return *tokens;
        }
        estimate_item_token_count(item)
    }
}

impl ContextManager {
    /// Bind a cost to the response between a physical sampling boundary and
    /// its generation record. Resume-only notices can change the absolute
    /// positions, never the width, relative reasoning offsets or payload.
    pub fn replayed_reasoning_key(
        &self,
        record: &ReasoningGenerationItem,
        span: std::ops::Range<usize>,
    ) -> Option<[u8; 32]> {
        let response = self.items.get(span.clone())?;
        if record.turn_id.is_empty()
            || record.end.checked_sub(record.start)? != response.len()
            || super::retirement::reasoning_span_digest(&self.items, span.start, span.end)?
                != record.reasoning_sha256
        {
            return None;
        }
        let prefix = super::token_accounting::response_prefix_len(response)?;
        single_reasoning_key(&response[..prefix])
    }

    /// Recheck that the exact encrypted payload survived installation once.
    /// A moved response is never evidence for position-based retirement.
    pub fn restore_reasoning_estimates(&mut self, estimates: HashMap<[u8; 32], TokenUsage>) {
        if estimates.is_empty() {
            return;
        }
        let mut matches = HashMap::new();
        for item in self.items.iter() {
            if let Some(digest) = key(item)
                && estimates.contains_key(&digest)
            {
                matches
                    .entry(digest)
                    .and_modify(|item| *item = None)
                    .or_insert(Some(item));
            }
        }
        for (digest, usage) in estimates {
            if let Some(Some(item)) = matches.remove(&digest)
                && usage.known_total().is_some()
            {
                self.reasoning_estimates.observe(std::slice::from_ref(item), &usage);
            }
        }
    }

    /// Revalidate positions and digest after resume-only history adjustments.
    /// Restore replay cost only, never the live usage or calibration ledger.
    pub fn restore_reasoning_generation(
        &mut self,
        record: ReasoningGenerationItem,
        usage: Option<&TokenUsage>,
    ) {
        let span = record.start..record.end;
        if self.note_reasoning_generation(record)
            && let Some(usage) = usage.filter(|usage| usage.known_total().is_some())
            && super::token_accounting::response_prefix_len(&self.items[span.clone()]).is_some()
        {
            self.reasoning_estimates.observe(&self.items[span], usage);
        }
    }

    pub fn estimate_history_item_tokens(&self, item: &ResponseItem) -> i64 {
        self.reasoning_estimates.estimate(item)
    }
}

impl SamplingReplaySnapshot {
    pub fn estimate_history_item_tokens(&self, item: &ResponseItem) -> i64 {
        self.reasoning_estimates.estimate(item)
    }
}
