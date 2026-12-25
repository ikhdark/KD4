//! Owns admission of scoped token receipts for one response.

use serde::Deserialize;

use crate::responses_stream::ScopedTokenReceiptLimit;
use crate::responses_stream::valid_receipt_identity;
use crate::ScopedTokenScope;

#[derive(Deserialize, serde::Serialize)]
pub(in crate::responses_stream) struct ScopedTokenReceipt {
    version: u64,
    response_id: String,
    evidence_ref: String,
    sequence: u64,
    scope: ScopedTokenScope,
    token_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_counts: Option<[u64; 3]>,
}

impl ScopedTokenScope {
    pub fn index(self) -> Option<usize> {
        match self {
            Self::Text => Some(0),
            Self::Reasoning => Some(1),
            Self::Tool => Some(2),
            Self::Complete => None,
        }
    }
}

// Only contiguous packets for one admitted response and evidence reference
// can prove increasing progress or complete token coverage.
#[derive(Default)]
pub(in crate::responses_stream) struct ScopedTokenProgress {
    evidence_ref: Option<String>,
    next_sequence: u64,
    total: u64,
    counts: [u64; 3],
}

impl ScopedTokenProgress {
    pub(in crate::responses_stream) fn accepts(
        &self,
        packet: &ScopedTokenReceipt,
        owner: &str,
        completed: bool,
        limit: ScopedTokenReceiptLimit,
    ) -> bool {
        packet.response_id == owner
            && valid_receipt_identity(&packet.response_id)
            && valid_receipt_identity(&packet.evidence_ref)
            && packet.version == 1
            && packet.sequence == self.next_sequence
            && self.evidence_ref.as_deref().is_none_or(|reference| reference == packet.evidence_ref)
            && match packet.scope.index() {
                Some(_) => !completed
                    && packet.scope_counts.is_none()
                    && (1..=limit.0.saturating_sub(self.total)).contains(&packet.token_count),
                None => completed && packet.token_count == 0
                    && packet.scope_counts == Some(self.counts),
            }
    }

    pub(in crate::responses_stream) fn record_progress(&mut self, packet: &ScopedTokenReceipt) -> bool {
        let Some(index) = packet.scope.index() else {
            return false;
        };
        self.evidence_ref.get_or_insert_with(|| packet.evidence_ref.clone());
        self.next_sequence += 1;
        self.total += packet.token_count;
        self.counts[index] += packet.token_count;
        true
    }
}
