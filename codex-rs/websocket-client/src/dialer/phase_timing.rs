//! Owns reporting how long each dial phase took.

use std::future::Future;

use codex_http_client::TransportIntervalObservation;
use codex_http_client::TransportIntervalObserver;
use codex_http_client::TransportIntervalOutcome;

#[derive(Clone, Copy)]
pub(super) enum DialPhase {
    WarmAcquire,
    DnsLookup,
    TcpConnect,
    ProxyTls,
    ProxyTunnel,
    DestinationTls,
    Upgrade,
}

impl DialPhase {
    pub(super) fn report(
        self,
        observer: &TransportIntervalObserver,
        started_at: std::time::Instant,
        outcome: TransportIntervalOutcome,
    ) {
        let (phase, provenance) = match self {
            Self::WarmAcquire => (TransportIntervalObservation::WARM_WEBSOCKET_ACQUISITION, "websocket_warm_stream_pool"),
            Self::DnsLookup => ("dns_lookup", "websocket_host_resolver"),
            Self::TcpConnect => ("tcp_connect", "websocket_happy_eyeballs_dial"),
            Self::ProxyTls => ("tls_handshake", "websocket_proxy_tls"),
            Self::ProxyTunnel => ("proxy_connect", "websocket_proxy_tunnel"),
            Self::DestinationTls => ("tls_handshake", "websocket_destination_tls"),
            Self::Upgrade => ("websocket_upgrade", "websocket_http_upgrade"),
        };
        observer(TransportIntervalObservation {
            phase,
            started_at,
            completed_at: std::time::Instant::now(),
            wire_bytes: None,
            provenance,
            connection_id: None,
            connection_scoped: true,
            outcome: match outcome {
                TransportIntervalOutcome::Unfinished => "abandoned",
                TransportIntervalOutcome::Success => "success",
                TransportIntervalOutcome::Failure => "failed",
            },
        });
    }
}

pub(super) async fn observe_dial_interval<T, E>(
    observer: Option<&TransportIntervalObserver>,
    phase: DialPhase,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    struct DialInterval<'a> {
        observer: &'a TransportIntervalObserver,
        phase: DialPhase,
        started_at: std::time::Instant,
        outcome: TransportIntervalOutcome,
    }

    impl Drop for DialInterval<'_> {
        fn drop(&mut self) {
            self.phase.report(self.observer, self.started_at, self.outcome);
        }
    }

    let mut interval = observer.map(|observer| DialInterval {
        observer,
        phase,
        started_at: std::time::Instant::now(),
        outcome: TransportIntervalOutcome::Unfinished,
    });
    let result = future.await;
    if let Some(interval) = &mut interval {
        interval.outcome = TransportIntervalOutcome::from(&result);
    }
    result
}
