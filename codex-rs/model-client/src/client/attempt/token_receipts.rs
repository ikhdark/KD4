//! Owns the measured token totals for one attempt.

use codex_api::ProviderPhase;
use codex_api::ScopedTokenScope;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(super) enum TokenReceiptBasis {
    #[default]
    #[serde(rename = "provider_output_text_logprobs")]
    TextLogprobs,
    #[serde(rename = "provider_scoped_token_receipts_v1")]
    Scoped,
}

/// Complete, provider-identified token receipts, aggregated without token content.
/// Tokens in one provider batch share the same client receipt timestamp.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub(super) struct ModelTokenReceipts {
    pub(super) version: u32,
    pub(super) basis: TokenReceiptBasis,
    pub(super) token_count: u64,
    pub(super) first_token_us: Option<u64>,
    /// Exclude the whole initial batch from rates over the first-to-last receipt span.
    pub(super) first_batch_tokens: Option<u64>,
    pub(super) last_token_us: Option<u64>,
    pub(super) max_inter_token_gap_us: Option<u64>,
    pub(super) inter_token_stall_count: u64,
    pub(super) inter_token_stall_us: u64,
    pub(super) reported_output_tokens: Option<u64>,
    pub(super) complete: bool,
    pub(super) text_complete: bool,
    pub(super) text_delta_bytes: u64,
    pub(super) text_final_bytes: u64,
    pub(super) invalid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) scopes: Option<ModelTokenScopes>,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub(super) struct ModelTokenScopes {
    response_id: String,
    evidence_ref: String,
    next_sequence: u64,
    counts: [u64; 3],
    reported_counts: Option<[u64; 3]>,
    reported_reasoning_tokens: Option<u64>,
}

impl ModelTokenReceipts {
    pub(super) fn record_batch(&mut self, count: u64, now_us: u64) {
        if let Some(previous) = self.last_token_us {
            self.invalid |= now_us < previous;
            let gap = now_us.saturating_sub(previous);
            self.max_inter_token_gap_us = Some(self.max_inter_token_gap_us.unwrap_or(0).max(gap));
            if gap >= codex_api::STREAM_STALL_US {
                self.inter_token_stall_count = self.inter_token_stall_count.saturating_add(1);
                self.inter_token_stall_us = self.inter_token_stall_us.saturating_add(gap);
            }
        }
        self.token_count = self.token_count.saturating_add(count);
        self.first_token_us.get_or_insert(now_us);
        self.first_batch_tokens.get_or_insert(count);
        self.last_token_us = Some(now_us);
        if self.token_count > 1 {
            self.max_inter_token_gap_us.get_or_insert(0);
        }
        let ceiling = if self.basis == TokenReceiptBasis::Scoped {
            codex_api::MAX_SCOPED_RECEIPT_OUTPUT_TOKENS
        } else {
            262_144
        };
        self.invalid |= count == 0 || self.token_count > ceiling
            || now_us == u64::MAX || self.inter_token_stall_us == u64::MAX;
    }

    pub(super) fn record_scoped(&mut self, packet: &serde_json::Value, expected: Option<&str>, phase: ProviderPhase,
                     observation: &codex_api::ProviderObservation, now_us: u64) {
        self.invalid |= self.basis != TokenReceiptBasis::Scoped || self.complete;
        let identity = packet.get("response_id").and_then(serde_json::Value::as_str);
        let reference = packet.get("evidence_ref").and_then(serde_json::Value::as_str);
        let Some(scope) = packet.get("scope").and_then(serde_json::Value::as_str)
            .and_then(ScopedTokenScope::from_wire)
        else {
            self.invalid = true;
            return;
        };
        let count = packet.get("token_count").and_then(serde_json::Value::as_u64);
        let sequence = packet.get("sequence").and_then(serde_json::Value::as_u64);
        let scopes = self.scopes.get_or_insert_with(ModelTokenScopes::default);
        self.invalid |= packet.get("version").and_then(serde_json::Value::as_u64) != Some(1)
            || expected.is_none() || identity != expected || observation.response_id.as_deref() != expected
            || !reference.is_some_and(|value| !value.trim().is_empty() && value.len() <= 256)
            || sequence != Some(scopes.next_sequence) || scopes.next_sequence > codex_api::MAX_SCOPED_RECEIPT_OUTPUT_TOKENS;
        if self.invalid {
            return;
        }
        let identity = identity.unwrap_or_default();
        let reference = reference.unwrap_or_default();
        if scopes.next_sequence == 0 {
            scopes.response_id = identity.to_owned();
            scopes.evidence_ref = reference.to_owned();
        }
        self.invalid |= scopes.response_id != identity || scopes.evidence_ref != reference;
        scopes.next_sequence = scopes.next_sequence.saturating_add(1);
        let Some(index) = scope.index() else {
            let reported = packet.get("scope_counts").cloned()
                .and_then(|value| serde_json::from_value::<[u64; 3]>(value).ok());
            scopes.reported_counts = reported;
            scopes.reported_reasoning_tokens = observation.reported_reasoning_tokens;
            self.reported_output_tokens = observation.reported_output_tokens;
            self.complete = !self.invalid && phase == ProviderPhase::Completed && count == Some(0)
                && reported == Some(scopes.counts)
                && scopes.reported_reasoning_tokens == Some(scopes.counts[1])
                && self.reported_output_tokens == Some(self.token_count)
                && scopes.counts.iter().copied().sum::<u64>() == self.token_count;
            self.invalid |= !self.complete;
            return;
        };
        if phase != ProviderPhase::ScopedOutputTokens
            || !count.is_some_and(|value| (1..=codex_api::MAX_SCOPED_RECEIPT_OUTPUT_TOKENS).contains(&value))
        {
            self.invalid = true;
            return;
        }
        let count = count.unwrap_or_default();
        scopes.counts[index] = scopes.counts[index].saturating_add(count);
        self.record_batch(count, now_us);
    }
}
