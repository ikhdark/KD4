//! Owns interrupt or rollback requests that wait for an event before their reply.

use crate::outgoing_message::ConnectionRequestId;
use super::ThreadState;

pub(super) struct PendingInterrupt {
    request_id: ConnectionRequestId,
    turn_id: String,
    cancelled: tokio_util::sync::CancellationToken,
}

pub(super) struct PendingRollback {
    request_id: ConnectionRequestId,
    cancelled: tokio_util::sync::CancellationToken,
}

impl ThreadState {
    pub(crate) fn reserve_interrupt(
        &mut self,
        request_id: ConnectionRequestId,
        turn_id: String,
    ) -> tokio_util::sync::DropGuard {
        // A dropped request invalidates its entry synchronously, even while the
        // async ThreadState mutex is held elsewhere. Prune those tombstones on
        // each admission; terminal draining also removes and filters them.
        self.pending_interrupts
            .retain(|pending| !pending.cancelled.is_cancelled());
        let cancelled = tokio_util::sync::CancellationToken::new();
        let guard = cancelled.clone().drop_guard();
        self.pending_interrupts.push(PendingInterrupt {
            request_id,
            turn_id,
            cancelled,
        });
        guard
    }

    pub(crate) fn take_pending_interrupts(&mut self, turn_id: &str) -> Vec<ConnectionRequestId> {
        let mut requests = Vec::new();
        self.pending_interrupts.retain(|pending| {
            if pending.cancelled.is_cancelled() {
                return false;
            }
            if pending.turn_id == turn_id {
                requests.push(pending.request_id.clone());
                return false;
            }
            true
        });
        requests
    }

    /// Claim a response when core settled without an abort event (or before its delivery).
    pub(crate) fn finish_interrupt(&mut self, request_id: &ConnectionRequestId) -> bool {
        let mut pending_response = false;
        self.pending_interrupts.retain(|pending| {
            if &pending.request_id == request_id {
                pending_response = !pending.cancelled.is_cancelled();
                return false;
            }
            true
        });
        pending_response
    }

    pub(crate) fn reserve_rollback(
        &mut self,
        request_id: ConnectionRequestId,
    ) -> Option<tokio_util::sync::DropGuard> {
        if self.has_pending_rollback() {
            return None;
        }
        let cancelled = tokio_util::sync::CancellationToken::new();
        let guard = cancelled.clone().drop_guard();
        self.pending_rollbacks = Some(PendingRollback {
            request_id,
            cancelled,
        });
        Some(guard)
    }

    pub(crate) fn has_pending_rollback(&self) -> bool {
        self.pending_rollbacks
            .as_ref()
            .is_some_and(|pending| !pending.cancelled.is_cancelled())
    }

    pub(crate) fn take_pending_rollback(&mut self) -> Option<ConnectionRequestId> {
        self.pending_rollbacks
            .take()
            .filter(|pending| !pending.cancelled.is_cancelled())
            .map(|pending| pending.request_id)
    }
}
