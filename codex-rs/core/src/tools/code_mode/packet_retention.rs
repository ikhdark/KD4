//! Owns the ordered storage work queued behind a cell's packet.

use std::sync::Arc;

use codex_code_mode::CellId;

use crate::tools::code_mode::CodeModeService;
use crate::session::session::Session;
use crate::tools::code_mode::PacketRetentionTail;
use futures::FutureExt;
use std::sync::atomic::Ordering;

impl CodeModeService {
    async fn flush_packet_retention(&self, cell_id: &CellId) {
        // Snapshot without removing the tail: cancellation of a wait must not
        // break ordering, and a live cell may enqueue more work during a yield.
        let tail = self.lock_packets()
            .metrics(cell_id.as_str())
            .and_then(|metrics| metrics.retention_tail.clone());
        if let Some(tail) = tail {
            tail.await;
        }
    }

    pub(in crate::tools::code_mode) async fn observe_packet_retention(
        &self,
        cell_id: &CellId,
        terminating: bool,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> bool {
        let flush = self.flush_packet_retention(cell_id);
        tokio::pin!(flush);
        tokio::select! {
            biased;
            _ = &mut flush => true,
            _ = cancellation.cancelled() => false,
            _ = async {
                if terminating { tokio::time::sleep(std::time::Duration::from_millis(100)).await; }
                else { std::future::pending::<()>().await; }
            } => false,
        }
    }
}

struct PacketArchiveReservation {
    pending: Arc<std::sync::atomic::AtomicUsize>,
    _cell_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

impl Drop for PacketArchiveReservation {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

impl CodeModeService {
    pub(in crate::tools::code_mode) fn queue_packet_retention(
        &self,
        session: &Session,
        cell_id: &CellId,
        passive: bool,
        retention: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> (Option<PacketRetentionTail>, PacketRetentionTail) {
        let (done, receiver) = tokio::sync::oneshot::channel();
        let tail = async move {
            let _ = receiver.await;
        }
        .boxed()
        .shared();
        let mut admission = self.lock_packets();
        let mut reservation = None;
        let mut saturated = false;
        let previous = admission.metrics_mut(cell_id.as_str()).and_then(|metrics| {
            if passive {
                let pending = Arc::clone(metrics.archive_pending.get_or_insert_with(Default::default));
                // Bound accepted work per cell; excess is bounded by the
                // runtime's outstanding callbacks. The permit also bounds
                // outstanding archives from cells that have already ended.
                saturated = pending.fetch_add(1, Ordering::Relaxed) >= 4;
                reservation = Some(PacketArchiveReservation {
                    pending,
                    _cell_permit: metrics.receipt_permit.clone(),
                });
                metrics.archive_tail.replace(tail.clone())
            } else {
                metrics.retention_tail.replace(tail.clone())
            }
        });
        drop(admission);
        let backpressure = if !passive || saturated { previous.clone() } else { None };
        // Accepted work belongs to the session, not its observer. Passive
        // archival is ordered independently of required packet durability.
        session.terminal_tasks.spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            retention.await;
            drop(reservation);
            let _ = done.send(());
        });
        (backpressure, tail)
    }
}
