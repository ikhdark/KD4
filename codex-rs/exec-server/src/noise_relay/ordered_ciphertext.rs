use std::collections::BTreeMap;

use crate::ExecServerError;

pub(crate) const CIPHERTEXT_GAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
pub(crate) const CIPHERTEXT_GAP_TIMEOUT_REASON: &str = "Noise relay ciphertext gap timed out";

const MAX_REORDER_DISTANCE: u32 = 64;
const MAX_PENDING_BYTES: usize = 1024 * 1024;

/// Reorders relay records before they reach Noise's implicit receive nonce.
/// The window is bounded, and each sequence number is released at most once.
#[derive(Default)]
pub(crate) struct OrderedCiphertextFrames {
    next_seq: u32,
    pending: BTreeMap<u32, PendingCiphertext>,
    pending_bytes: usize,
    gap_deadline: Option<tokio::time::Instant>,
}

struct PendingCiphertext {
    payload: Vec<u8>,
    received_at: tokio::time::Instant,
}

impl OrderedCiphertextFrames {
    pub(crate) fn gap_deadline(&self) -> Option<tokio::time::Instant> {
        self.gap_deadline
    }
    pub(crate) fn exclude_read_pause(&mut self, paused_at: tokio::time::Instant, now: tokio::time::Instant) {
        for pending in self.pending.values_mut() {
            pending.received_at += now.saturating_duration_since(paused_at.max(pending.received_at));
        }
        self.refresh_gap_deadline();
    }

    /// Accept one relay record and return the newly contiguous ciphertext run.
    ///
    /// Returns nothing for duplicates or while a gap remains. Closing a gap also
    /// releases any buffered records that now follow it contiguously.
    pub(crate) fn push(
        &mut self,
        seq: u32,
        payload: Vec<u8>,
    ) -> Result<impl Iterator<Item = Vec<u8>> + use<>, ExecServerError> {
        let ready = |first: Option<Vec<u8>>, tail: Vec<Vec<u8>>| first.into_iter().chain(tail);
        // Keep the first ciphertext for a sequence. Later copies are duplicates.
        if seq < self.next_seq || self.pending.contains_key(&seq) {
            return Ok(ready(None, Vec::new()));
        }
        if seq > self.next_seq {
            // Bound both the sequence gap and buffered bytes.
            if seq - self.next_seq > MAX_REORDER_DISTANCE {
                return Err(ExecServerError::Protocol(
                    "Noise relay ciphertext exceeds reorder window".to_string(),
                ));
            }
            let pending_bytes = self.pending_bytes + payload.len();
            if pending_bytes > MAX_PENDING_BYTES {
                return Err(ExecServerError::Protocol(
                    "Noise relay pending ciphertext buffer is full".to_string(),
                ));
            }
            let received_at = tokio::time::Instant::now();
            self.gap_deadline
                .get_or_insert(received_at + CIPHERTEXT_GAP_TIMEOUT);
            self.pending.insert(
                seq,
                PendingCiphertext {
                    payload,
                    received_at,
                },
            );
            self.pending_bytes = pending_bytes;
            return Ok(ready(None, Vec::new()));
        }

        // Release the expected record and anything now contiguous behind it.
        // Keep the ordinary in-order record inline; only a reordered tail needs
        // an allocation. Finish sequence checks before returning any ciphertext.
        let mut tail = Vec::new();
        self.advance()?;
        while let Some(pending) = self.pending.remove(&self.next_seq) {
            self.pending_bytes -= pending.payload.len();
            tail.push(pending.payload);
            self.advance()?;
        }
        // Only records still ahead of the new head can be evidence of this gap.
        self.refresh_gap_deadline();
        Ok(ready(Some(payload), tail))
    }

    fn refresh_gap_deadline(&mut self) {
        self.gap_deadline = self.pending.values()
            .map(|pending| pending.received_at + CIPHERTEXT_GAP_TIMEOUT)
            .min();
    }

    fn advance(&mut self) -> Result<(), ExecServerError> {
        self.next_seq = self.next_seq.checked_add(1).ok_or_else(|| {
            ExecServerError::Protocol("Noise relay sequence number exhausted".to_string())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_in_order_and_ignores_duplicate_ciphertext() {
        let mut frames = OrderedCiphertextFrames::default();
        assert!(frames.push(2, vec![2]).unwrap().next().is_none());
        assert!(frames.push(2, vec![9]).unwrap().next().is_none());
        let gap_deadline = frames.gap_deadline();
        assert!(gap_deadline.is_some());

        assert!(frames.push(0, vec![0]).unwrap().eq([vec![0]]));
        assert_eq!(frames.gap_deadline(), gap_deadline);
        assert!(frames.push(0, vec![9]).unwrap().next().is_none());
        assert!(frames.push(1, vec![1]).unwrap().eq([vec![1], vec![2]]));
        assert_eq!(frames.gap_deadline(), None);
        assert!(frames.push(3, vec![3]).unwrap().eq([vec![3]]));
    }

    #[test]
    fn exhausted_sequence_refuses_the_entire_contiguous_run() {
        let mut frames = OrderedCiphertextFrames {
            next_seq: u32::MAX - 1,
            ..Default::default()
        };
        assert!(frames.push(u32::MAX, vec![1]).unwrap().next().is_none());
        assert!(frames.push(u32::MAX - 1, vec![0]).is_err());
    }
}
