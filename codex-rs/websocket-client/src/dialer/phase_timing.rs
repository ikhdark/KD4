//! Owns reporting how long each phase of a WebSocket dial took.

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

tokio::task_local! {
    static OBSERVER: DialObserver;
}

/// Told about each phase of a dial when it ends, on the task that dials.
pub type DialObserver = Arc<dyn Fn(DialInterval) + Send + Sync>;

/// One phase of a dial. A phase that never started has no interval.
#[derive(Clone, Copy, Debug)]
pub struct DialInterval {
    pub phase: DialPhase,
    pub started_at: Instant,
    pub completed_at: Instant,
    pub outcome: DialOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialPhase {
    /// Taking an established transport from the warm pool, which replaces the
    /// lookup, the connection and TLS.
    WarmAcquire,
    DnsLookup,
    TcpConnect,
    ProxyTls,
    ProxyTunnel,
    DestinationTls,
    Upgrade,
}

impl DialPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WarmAcquire => "websocket_warm_transport_acquire",
            Self::DnsLookup => "dns_lookup",
            Self::TcpConnect => "tcp_connect",
            Self::ProxyTls | Self::DestinationTls => "tls_handshake",
            Self::ProxyTunnel => "proxy_connect",
            Self::Upgrade => "websocket_upgrade",
        }
    }

    /// The part of the dialer that measured the phase.
    pub fn provenance(self) -> &'static str {
        match self {
            Self::WarmAcquire => "websocket_warm_stream_pool",
            Self::DnsLookup => "websocket_host_resolver",
            Self::TcpConnect => "websocket_happy_eyeballs_dial",
            Self::ProxyTls => "websocket_proxy_tls",
            Self::ProxyTunnel => "websocket_proxy_tunnel",
            Self::DestinationTls => "websocket_destination_tls",
            Self::Upgrade => "websocket_http_upgrade",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialOutcome {
    Success,
    Failed,
    /// The dial was dropped before the phase ended.
    Abandoned,
}

impl DialOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Abandoned => "abandoned",
        }
    }
}

/// Runs `dial` with `observer` told about its phases.
pub async fn observe_dial<F: Future>(observer: DialObserver, dial: F) -> F::Output {
    OBSERVER.scope(observer, dial).await
}

pub(super) fn current_observer() -> Option<DialObserver> {
    OBSERVER.try_with(Arc::clone).ok()
}

pub(super) fn report(
    observer: &DialObserver,
    phase: DialPhase,
    started_at: Instant,
    outcome: DialOutcome,
) {
    observer(DialInterval {
        phase,
        started_at,
        completed_at: Instant::now(),
        outcome,
    });
}

pub(super) async fn observe_phase<T, E>(
    observer: Option<&DialObserver>,
    phase: DialPhase,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    struct Pending<'a> {
        observer: &'a DialObserver,
        phase: DialPhase,
        started_at: Instant,
        outcome: DialOutcome,
    }

    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            report(self.observer, self.phase, self.started_at, self.outcome);
        }
    }

    let mut pending = observer.map(|observer| Pending {
        observer,
        phase,
        started_at: Instant::now(),
        outcome: DialOutcome::Abandoned,
    });
    let result = future.await;
    if let Some(pending) = &mut pending {
        pending.outcome = if result.is_ok() {
            DialOutcome::Success
        } else {
            DialOutcome::Failed
        };
    }
    result
}
