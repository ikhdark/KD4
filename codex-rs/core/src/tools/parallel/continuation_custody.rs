//! Owns the continuation receipts a direct result carries until history admits them.

use crate::tools::code_mode::PendingContinuationAcknowledgment;
use crate::tools::parallel::direct_settlement::ReturnedDirectCall;
use crate::tools::registry::AnyToolResult;

impl ReturnedDirectCall<'_> {
    pub(super) fn take_continuations(
        &self,
        response: &mut AnyToolResult,
        owner_key: Option<&str>,
    ) -> Option<PendingContinuationAcknowledgment> {
        let signal_collector = &self.runtime.sampling_request_signals;
        let mut pending_receipts = Vec::new();
        let carried_identities = response.deterministic_continuation_receipts()
            .iter()
            .filter_map(codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt::runtime_identity)
            .collect::<std::collections::HashSet<_>>();
        if let Some(owner_key) = owner_key {
            let mut continuations = self
                .runtime
                .session
                .services
                .code_mode_service
                .owner_drained_continuation_snapshot(owner_key);
            // A clean cell already consumed these pages into its
            // computed answer. Retain custody until admission, but
            // do not reattach their raw pages to that same carrier.
            continuations.retain(|continuation| continuation.receipt.runtime_identity()
                .is_none_or(|identity| !carried_identities.contains(&identity)));
            let accepted = response.merge_owner_drained_continuations(continuations);
            if let Some(collector) = signal_collector {
                collector
                    .record_accepted_deterministic_continuation_receipts(&accepted);
            }
            pending_receipts.extend(accepted);
        }
        let receipts = response.deterministic_continuation_receipts();
        if let Some(collector) = signal_collector {
            collector.record_accepted_deterministic_continuation_receipts(&receipts);
        }
        pending_receipts.extend(receipts);
        owner_key
            .filter(|_| !pending_receipts.is_empty())
            .map(|owner_key| PendingContinuationAcknowledgment {
                owner_key: owner_key.to_owned(),
                receipts: pending_receipts,
            })
    }
}
