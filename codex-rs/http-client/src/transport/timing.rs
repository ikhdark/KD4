//! Per-attempt transport timing, connector observations and response-stream handoff.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

tokio::task_local! {
    static TRANSPORT_TIMING: TransportTimingContext;
}

/// A real connector-owned interval. Application send/header/body awaits are
/// not isolated socket transfer, TCP RTT, DNS, or TLS evidence.
#[derive(Clone, Copy, Debug)]
pub struct TransportIntervalObservation {
    pub phase: &'static str,
    pub started_at: std::time::Instant,
    pub completed_at: std::time::Instant,
    pub wire_bytes: Option<u64>,
    /// Static source label only; never a URL, header or payload.
    pub provenance: &'static str,
    /// Process-local connector identity; socket traffic is not request-exclusive.
    pub connection_id: Option<u64>,
    pub connection_scoped: bool,
    pub outcome: &'static str,
}

impl TransportIntervalObservation {
    pub const WARM_WEBSOCKET_ACQUISITION: &'static str = "websocket_warm_transport_acquire";

    pub fn is_warm_websocket_acquisition(&self) -> bool {
        self.phase == Self::WARM_WEBSOCKET_ACQUISITION
    }
}

pub type TransportIntervalObserver = std::sync::Arc<
    dyn Fn(TransportIntervalObservation) + Send + Sync,
>;

/// Delivery health is separate from the interval observer and may be retained
/// by request diagnostics without extending the observer's lifetime.
pub use reqwest::kd4_timing::ObserverHealth as TransportObserverHealth;

/// Content-free coverage of callbacks only; this does not attest to all
/// transport operations, request delivery, or provider execution.
pub fn transport_observer_health_diagnostics(health: &TransportObserverHealth) -> serde_json::Value {
    fn scope(counts: reqwest::kd4_timing::DeliveryCounts, closed: bool) -> serde_json::Value {
        let saturated = [counts.expected, counts.delivered, counts.panicked,
            counts.unwind_suppressed, counts.expired, counts.pending_intervals]
            .contains(&u32::MAX);
        let coverage = if saturated {
            "counter_saturated"
        } else if counts.panicked != 0 || counts.unwind_suppressed != 0 || counts.expired != 0 {
            "delivery_lost"
        } else if !closed || counts.pending_intervals != 0 || counts.expected != counts.delivered {
            "unsettled"
        } else if counts.expected == 0 {
            "not_observed"
        } else {
            "observed_deliveries_complete"
        };
        serde_json::json!({
            "coverage": coverage,
            "expected": counts.expected, "delivered": counts.delivered,
            "panicked": counts.panicked, "unwindSuppressed": counts.unwind_suppressed,
            "expired": counts.expired, "pendingIntervals": counts.pending_intervals,
        })
    }

    let snapshot = health.snapshot();
    let closed = snapshot.closed_at.is_some();
    serde_json::json!({
        "windowClosed": closed,
        "windowDurationUs": snapshot.closed_at.and_then(|end| end.checked_duration_since(snapshot.started_at))
            .and_then(|duration| u64::try_from(duration.as_micros()).ok()),
        "request": scope(snapshot.request, closed),
        "connection": scope(snapshot.connection, closed),
    })
}

struct ConnectorObservationWindow(Arc<TransportObserverHealth>);

impl Drop for ConnectorObservationWindow {
    fn drop(&mut self) {
        self.0.close();
    }
}

type PreparationTimings = Arc<Mutex<[Option<Duration>; 2]>>;

struct TransportTimingContext {
    timing: std::cell::Cell<TransportTiming>,
    preparation: PreparationTimings,
    interval_observer: Option<TransportIntervalObserver>,
    connector_observer: Option<reqwest::kd4_timing::Observer>,
}

impl TransportTimingContext {
    fn new(
        interval_observer: Option<TransportIntervalObserver>,
        window: Option<ConnectorObservationWindow>,
    ) -> Self {
        let connector_observer = interval_observer.as_ref().map(|observer| {
            let observer = observer.clone();
            std::sync::Arc::new(move |event: reqwest::kd4_timing::Event| {
                // Close only when the last callback owner (including a
                // returned body or timing handoff) actually releases it.
                let _window = &window;
                observer(TransportIntervalObservation { phase: event.phase,
                    started_at: event.started_at, completed_at: event.completed_at,
                    wire_bytes: event.wire_bytes, provenance: "kd4_transport_fork_v1",
                    connection_id: Some(event.connection_id),
                    connection_scoped: event.connection_scoped, outcome: event.outcome });
            }) as reqwest::kd4_timing::Observer
        });
        Self {
            timing: std::cell::Cell::new(TransportTiming::default()),
            preparation: Arc::default(),
            interval_observer,
            connector_observer,
        }
    }

    fn snapshot(&self) -> TransportTiming {
        let mut timing = self.timing.get();
        let preparation = self
            .preparation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(duration) = preparation[TransportPreparationPhase::ProxyResolution as usize] {
            add_duration(&mut timing.proxy_resolution, duration);
        }
        if let Some(duration) = preparation[TransportPreparationPhase::ClientPoolSelection as usize]
        {
            add_duration(&mut timing.client_pool_selection, duration);
        }
        timing
    }

    fn snapshot_for_handoff(&self) -> Self {
        Self {
            timing: std::cell::Cell::new(self.snapshot()),
            preparation: Arc::default(),
            interval_observer: self.interval_observer.clone(),
            connector_observer: self.connector_observer.clone(),
        }
    }
}

fn add_duration(total: &mut Option<Duration>, duration: Duration) {
    *total = Some(total.unwrap_or_default().saturating_add(duration));
}

/// A local interval can be dropped before its future returns. Each observer
/// keeps its own established labels for these outcomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportIntervalOutcome {
    Unfinished,
    Success,
    Failure,
}

impl<T, E> From<&Result<T, E>> for TransportIntervalOutcome {
    fn from(result: &Result<T, E>) -> Self {
        match result {
            Ok(_) => Self::Success,
            Err(_) => Self::Failure,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TransportPreparationPhase {
    ProxyResolution,
    ClientPoolSelection,
}

impl TransportPreparationPhase {
    pub(crate) fn start(self) -> TransportPreparationGuard {
        let active = TRANSPORT_TIMING
            .try_with(|context| (context.preparation.clone(), Instant::now()))
            .ok();
        TransportPreparationGuard {
            phase: self,
            active,
            outcome: TransportIntervalOutcome::Unfinished,
        }
    }
}

/// Holds the originating accumulator even when dropped outside the task-local
/// scope. A phase is absent rather than zero when it never started.
pub(crate) struct TransportPreparationGuard {
    phase: TransportPreparationPhase,
    active: Option<(PreparationTimings, Instant)>,
    outcome: TransportIntervalOutcome,
}

impl TransportPreparationGuard {
    pub(crate) async fn observe<T, E>(
        mut self,
        future: impl std::future::Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let result = future.await;
        self.outcome = TransportIntervalOutcome::from(&result);
        result
    }
}

impl Drop for TransportPreparationGuard {
    fn drop(&mut self) {
        let Some((preparation, started_at)) = self.active.take() else {
            return;
        };
        let elapsed = started_at.elapsed();
        add_duration(
            &mut preparation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[self.phase as usize],
            elapsed,
        );
        let phase = match self.phase {
            TransportPreparationPhase::ProxyResolution => "proxy_resolution",
            TransportPreparationPhase::ClientPoolSelection => "client_pool_selection",
        };
        tracing::event!(
            target: super::TRACE_TARGET,
            tracing::Level::TRACE,
            event.name = "codex.http.route_preparation",
            phase,
            duration_us = elapsed.as_micros() as u64,
            outcome = match self.outcome {
                TransportIntervalOutcome::Unfinished => "cancelled",
                TransportIntervalOutcome::Success => "success",
                TransportIntervalOutcome::Failure => "error",
            },
        );
    }
}

/// Retain this handle before moving I/O to another task/thread or returning a
/// body stream. It remains bound to the originating physical retry attempt.
/// Do not reuse it for later requests or unrelated pooled-connection traffic.
pub fn current_transport_interval_observer() -> Option<TransportIntervalObserver> {
    TRANSPORT_TIMING.try_with(|context| context.interval_observer.clone()).ok().flatten()
}

pub fn observe_transport_interval(observation: TransportIntervalObservation) {
    if let Some(observer) = current_transport_interval_observer() { observer(observation); }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TransportTiming {
    /// Concrete reqwest handoff, not proof of a socket write or provider receipt.
    pub send_started_at: Option<std::time::Instant>,
    pub response_headers_at: Option<std::time::Instant>,
    /// First nonempty raw response-body chunk, before SSE framing/decoding.
    pub first_response_body_byte_at: Option<std::time::Instant>,
    pub response_headers: Option<std::time::Duration>,
    pub proxy_resolution: Option<std::time::Duration>,
    pub client_pool_selection: Option<std::time::Duration>,
    /// The routed connect failed before sending the initial HTTP request.
    /// A failed connection after a redirect does not establish this.
    pub initial_request_not_sent: bool,
}

/// Captures send-to-headers latency from the concrete transport, excluding auth,
/// request encoding and response body reads. This cumulative interval includes
/// route selection, redirects, connection setup and upload; it is not a DNS, TCP or TLS measurement.
/// The task-local scope isolates concurrent requests and is dropped on cancellation.
pub async fn capture_transport_timing<F: std::future::Future>(
    future: F,
) -> (F::Output, TransportTiming) {
    capture_transport_timing_observed(future, None).await
}

pub async fn capture_transport_timing_observed<F: std::future::Future>(
    future: F, observer: Option<TransportIntervalObserver>,
) -> (F::Output, TransportTiming) {
    capture_transport_timing_with_health(future, observer, None).await
}

/// Captures the existing transport observation scope with a caller-owned
/// delivery health window. The returned timing and transport result are
/// independent of that window's delivery status.
pub async fn capture_transport_timing_with_health<F: std::future::Future>(
    future: F,
    observer: Option<TransportIntervalObserver>,
    health: Option<Arc<TransportObserverHealth>>,
) -> (F::Output, TransportTiming) {
    let window = health.as_ref().map(|health| ConnectorObservationWindow(Arc::clone(health)));
    let context = TransportTimingContext::new(observer, window);
    let connector = context.connector_observer.as_ref().map(|observer| {
        match health.as_ref() {
            Some(health) => reqwest::kd4_timing::request_with_health(observer, health),
            None => reqwest::kd4_timing::request(observer),
        }
    });
    reqwest::kd4_timing::scope(connector, TRANSPORT_TIMING
        .scope(
            context,
            async move {
                let result = future.await;
                (result, TRANSPORT_TIMING.with(TransportTimingContext::snapshot))
            },
        )).await
}

pub(super) fn record_response_header_time(started_at: Instant) {
    let completed_at = Instant::now();
    let duration = completed_at.saturating_duration_since(started_at);
    record_timing(|timing| {
        timing.response_headers_at = Some(completed_at);
        timing.response_headers = Some(duration);
    });
    tracing::event!(
        target: super::TRACE_TARGET,
        tracing::Level::DEBUG,
        event.name = "codex.http.send_to_response_headers",
        duration_us = duration.as_micros() as u64,
        provenance = "transport_send_to_response_headers",
    );
}

pub(crate) fn record_timing(update: impl FnOnce(&mut TransportTiming)) {
    let _ = TRANSPORT_TIMING.try_with(|slot| {
        let mut timing = slot.timing.get();
        update(&mut timing);
        slot.timing.set(timing);
    });
}

pub(crate) fn record_send_started() {
    record_timing(|timing| {
        timing
            .send_started_at
            .get_or_insert_with(std::time::Instant::now);
    });
}

pub(crate) fn record_headers_received() {
    record_timing(|timing| {
        timing
            .response_headers_at
            .get_or_insert_with(std::time::Instant::now);
    });
}

/// Same-task scalar observations only: no locks, atomics, logging, or IO.
pub fn record_first_response_body_byte() {
    record_timing(|timing| {
        timing
            .first_response_body_byte_at
            .get_or_insert_with(std::time::Instant::now);
    });
}

pub fn current_transport_timing() -> TransportTiming {
    TRANSPORT_TIMING
        .try_with(TransportTimingContext::snapshot)
        .unwrap_or_default()
}

/// A snapshot transferred from the request that produced a stream to its owner.
pub struct TransportTimingHandoff(TransportTimingContext);

impl TransportTimingHandoff {
    /// Capture before leaving the originating request's timing scope.
    pub fn capture() -> Self {
        Self(
            TRANSPORT_TIMING
                .try_with(TransportTimingContext::snapshot_for_handoff)
                .unwrap_or_else(|_| TransportTimingContext::new(None, None)),
        )
    }

    /// Install the captured timing and observer for the consumer future.
    pub fn scope<F: std::future::Future>(self, future: F) -> impl std::future::Future<Output = F::Output> {
        TRANSPORT_TIMING.scope(self.0, future)
    }
}

/// Copies the active request's timing snapshot and observer into a future
/// before handing it to another task. Subsequent scalar updates are local to
/// the wrapped task. Without an active request timing scope, it starts empty.
pub fn with_transport_timing<F: std::future::Future>(
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    TransportTimingHandoff::capture().scope(future)
}
