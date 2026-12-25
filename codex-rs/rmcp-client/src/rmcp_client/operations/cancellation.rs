//! Owns telling the server that an in-flight request was abandoned.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rmcp::model::CancelledNotification;
use rmcp::model::CancelledNotificationParam;
use rmcp::model::ClientNotification;
use rmcp::model::RequestId;
use tokio::time::Instant;
use tokio::time;
use tracing::warn;

use crate::elicitation_timing::ElicitationOperationRegistration;
use crate::elicitation_timing::ElicitationPauseRegistry;
use crate::elicitation_timing::ElicitationPauseState;
use super::liveness::LIVENESS_PROBE_MAX;
use super::super::RunningClientService;

/// Upper bound for handing one request cancellation to the transport: control
/// capacity, queue admission and the local frame write. A draining stdio
/// transport takes this small control frame at once, so the ceiling matches the
/// liveness ping. Expiry is neither an acknowledgement nor proof of no delivery.
const CANCELLATION_DELIVERY_MAX: Duration = LIVENESS_PROBE_MAX;

/// Cancellation deliveries still waiting on any MCP transport in this process.
static PENDING_CANCELLATION_DELIVERIES: AtomicUsize = AtomicUsize::new(0);

struct PendingCancellationDelivery;

impl PendingCancellationDelivery {
    fn begin() -> (Self, usize) {
        let outstanding = PENDING_CANCELLATION_DELIVERIES.fetch_add(1, Ordering::Relaxed) + 1;
        (Self, outstanding)
    }
}

impl Drop for PendingCancellationDelivery {
    fn drop(&mut self) {
        PENDING_CANCELLATION_DELIVERIES.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct TrackedRequest {
    service: Arc<RunningClientService>,
    id: RequestId,
}

#[derive(Clone)]
pub(super) struct OperationRequestTracker {
    current: Arc<StdMutex<Option<TrackedRequest>>>,
    pub(super) dispatch_started: Arc<AtomicBool>,
    pub(super) pause_state: ElicitationPauseState,
    pub(super) pause_registry: Option<ElicitationPauseRegistry>,
}

impl OperationRequestTracker {
    pub(super) fn new(pause_registry: Option<ElicitationPauseRegistry>) -> Self {
        Self {
            current: Arc::default(),
            dispatch_started: Arc::default(),
            pause_state: ElicitationPauseState::new(),
            pause_registry,
        }
    }

    pub(super) fn register_pause(&self) -> Option<ElicitationOperationRegistration> {
        self.pause_registry
            .as_ref()
            .map(|registry| registry.register(self.pause_state.clone()))
    }

    pub(super) fn register(&self, service: Arc<RunningClientService>, id: RequestId) {
        *self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(TrackedRequest { service, id });
    }

    pub(super) fn clear(&self, id: &RequestId) {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.as_ref().is_some_and(|request| &request.id == id) {
            *current = None;
        }
    }

    pub(super) fn mark_pending_timeout(&self) -> bool {
        let current = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(request) = current.as_ref() else {
            return false;
        };
        request.service.service().liveness().lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_timeout();
        true
    }

    pub(super) async fn cancel_current(&self, reason: &str) {
        let request = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(TrackedRequest { service, id }) = request else {
            return;
        };
        let notification = ClientNotification::CancelledNotification(CancelledNotification::new(
            CancelledNotificationParam::new(Some(id.clone()), Some(reason.to_string())),
        ));
        // Requested, written to the transport and expired are separate
        // observations. None is a remote acknowledgement or replay permission;
        // the caller's completion-unknown result stands in every case.
        let (_pending, outstanding) = PendingCancellationDelivery::begin();
        let requested = Instant::now();
        tracing::debug!(
            target: "codex_rmcp_client::rmcp_client",
            %id, reason, outstanding, "MCP request cancellation requested"
        );
        match time::timeout(CANCELLATION_DELIVERY_MAX, service.send_notification(notification)).await {
            Ok(Ok(())) => tracing::debug!(
                target: "codex_rmcp_client::rmcp_client",
                %id,
                reason,
                elapsed = ?requested.elapsed(),
                "MCP request cancellation written to transport; remote outcome unknown"
            ),
            Ok(Err(error)) => warn!(
                target: "codex_rmcp_client::rmcp_client",
                "failed to send MCP request cancellation: {error}"
            ),
            Err(_) => {
                // A frame already queued may still be written later. Closing the
                // transport would fail unrelated in-flight calls on this service,
                // so only gate the next tools/call on the existing liveness ping.
                if self.pause_registry.is_some() {
                    let mut liveness = service
                        .service()
                        .liveness()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !liveness.suspect {
                        liveness.mark_timeout();
                    }
                }
                warn!(
                    target: "codex_rmcp_client::rmcp_client",
                    %id,
                    reason,
                    outstanding,
                    bound = ?CANCELLATION_DELIVERY_MAX,
                    "MCP request cancellation not written to transport within its bound; remote outcome unknown"
                );
            }
        }
    }
}

pub(super) struct OperationCancellationGuard {
    tracker: Option<OperationRequestTracker>,
    runtime: Option<tokio::runtime::Handle>,
}

impl OperationCancellationGuard {
    pub(super) fn new(tracker: OperationRequestTracker) -> Self {
        Self {
            tracker: Some(tracker),
            runtime: tokio::runtime::Handle::try_current().ok(),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.tracker = None;
    }
}

impl Drop for OperationCancellationGuard {
    fn drop(&mut self) {
        let Some(tracker) = self.tracker.take() else {
            return;
        };
        let Some(runtime) = self
            .runtime
            .take()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        else {
            return;
        };
        runtime.spawn(async move {
            tracker.cancel_current("request cancelled").await;
        });
    }
}
