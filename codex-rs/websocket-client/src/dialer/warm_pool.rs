use std::collections::HashMap;
use std::collections::VecDeque;
use std::hash::BuildHasher;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use std::time::Duration;

use codex_http_client::OutboundProxyRoute;
use rustls::ClientConfig;
use tokio::io::AsyncRead;
use tokio::runtime::Handle;
use tokio::runtime::Id;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio::time::timeout_at;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::Uri;

use crate::AsyncIo;
use crate::TcpNodelay;
use super::connect_routed_stream;
use super::websocket_port;

/// Pre-established transport streams (TCP, any proxy CONNECT and destination TLS) that await a
/// WebSocket upgrade. No upgrade bytes have been written to them: each upgrade sends its own
/// request, so thread identity and attestation headers stay per connection and only transport
/// setup is shared. A stream is used at most once, kept briefly and checked for a peer close.
const WARM_STREAM_MAX_AGE: Duration = Duration::from_secs(10);
/// Refill is speculative and detached from the foreground dial's budget.
const WARM_STREAM_REFILL_TIMEOUT: Duration = Duration::from_secs(10);
/// Pending and ready spares share this process-wide cap; a foreground dial never waits for one.
const MAX_WARM_SLOTS: usize = 16;
const MAX_RECENT_WARM_DEMAND: usize = 64;
/// `0` keeps transport establishment demand-driven.
const WARM_STREAM_POOL_ENV: &str = "CODEX_WEBSOCKET_TRANSPORT_POOL";

#[derive(PartialEq, Eq, Hash)]
pub(super) struct WarmStreamKey {
    runtime: Id,
    route: OutboundProxyRoute,
    target: String,
    tls_config: usize,
    tcp_nodelay: bool,
}

struct WarmStream {
    stream: Box<dyn AsyncIo>,
    ready_at: Instant,
    consumed: oneshot::Sender<()>,
    // Pins the configuration whose address is part of the key.
    _tls_config: Arc<ClientConfig>,
}

struct RecentWarmDemand {
    fingerprint: u64,
    at: std::time::Instant,
    // Keep the fingerprint's TLS allocation address unique without retaining the config.
    _tls_config: Weak<ClientConfig>,
}

#[derive(Default)]
struct WarmStreamPool {
    // None reserves the key for a refill; Some is its single ready stream.
    // The stored Arc also identifies the refill that owns the slot's lifetime.
    slots: HashMap<Arc<WarmStreamKey>, Option<WarmStream>>,
    recent_demand: VecDeque<RecentWarmDemand>,
}

static WARM_STREAMS: LazyLock<StdMutex<WarmStreamPool>> =
    LazyLock::new(|| StdMutex::new(WarmStreamPool::default()));

fn warm_streams() -> std::sync::MutexGuard<'static, WarmStreamPool> {
    WARM_STREAMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn warm_stream_key(
    runtime: Id,
    request: &Request,
    tls_config: &Arc<ClientConfig>,
    route: &OutboundProxyRoute,
    tcp_nodelay: TcpNodelay,
) -> Option<WarmStreamKey> {
    if std::env::var_os(WARM_STREAM_POOL_ENV).is_some_and(|value| value == "0") {
        return None;
    }
    let uri = request.uri();
    Some(WarmStreamKey {
        runtime,
        route: route.clone(),
        target: format!("{}://{}:{}", uri.scheme_str()?, uri.host()?, websocket_port(request).ok()?),
        tls_config: Arc::as_ptr(tls_config) as usize,
        tcp_nodelay: tcp_nodelay == TcpNodelay::Enabled,
    })
}

pub(super) fn take_warm_stream(key: &WarmStreamKey) -> Option<Box<dyn AsyncIo>> {
    // Each key holds at most one stream. Take it before checking liveness,
    // so polling and stream destruction don't hold up unrelated keys.
    let mut warm = {
        let mut pool = warm_streams();
        if pool.slots.get(key)?.is_none() {
            return None;
        }
        pool.slots.remove(key).flatten()?
    };
    // Removing the slot also retires its expiry task, even if the stream is stale or not quiet.
    drop(warm.consumed);
    (warm.ready_at.elapsed() <= WARM_STREAM_MAX_AGE && warm_stream_is_quiet(&mut warm.stream))
        .then_some(warm.stream)
}

/// A usable stream has nothing to read yet. End of stream, data or an error means the peer
/// closed it or wrote unsolicited bytes, so it is dropped rather than upgraded.
fn warm_stream_is_quiet(stream: &mut Box<dyn AsyncIo>) -> bool {
    let mut byte = [0_u8; 1];
    let mut buffer = tokio::io::ReadBuf::new(&mut byte);
    let waker = futures::task::noop_waker();
    let mut context = std::task::Context::from_waker(&waker);
    matches!(
        std::pin::Pin::new(stream).poll_read(&mut context, &mut buffer),
        std::task::Poll::Pending
    )
}

struct WarmRefill {
    key: Arc<WarmStreamKey>,
}

impl WarmRefill {
    fn reserve(key: WarmStreamKey, tls_config: &Arc<ClientConfig>) -> Option<Self> {
        let mut pool = warm_streams();
        // One successful upgrade is not evidence of near-term reuse. Only warm a key
        // after another successful upgrade inside the spare's useful lifetime.
        let now = std::time::Instant::now();
        while pool
            .recent_demand
            .front()
            .is_some_and(|entry| now.duration_since(entry.at) >= WARM_STREAM_MAX_AGE)
        {
            pool.recent_demand.pop_front();
        }
        // History need not retain credential-bearing route URLs. A fingerprint collision
        // can suggest a refill but never allow one slot's transport to satisfy another key.
        let fingerprint = pool.slots.hasher().hash_one(&key);
        let previous = pool.recent_demand.iter().position(|entry| entry.fingerprint == fingerprint);
        if let Some(index) = previous {
            pool.recent_demand.remove(index);
        } else if pool.recent_demand.len() >= MAX_RECENT_WARM_DEMAND {
            pool.recent_demand.pop_front();
        }
        pool.recent_demand.push_back(RecentWarmDemand {
            fingerprint,
            at: now,
            _tls_config: Arc::downgrade(tls_config),
        });
        if previous.is_none() || pool.slots.len() >= MAX_WARM_SLOTS || pool.slots.contains_key(&key)
        {
            return None;
        }
        let key = Arc::new(key);
        pool.slots.insert(Arc::clone(&key), None);
        Some(Self { key })
    }

    fn publish(&self, warm: WarmStream) -> bool {
        let mut pool = warm_streams();
        // Only this refill can replace its pending reservation with a stream.
        let Some(slot @ None) = pool.slots.get_mut(self.key.as_ref()) else {
            return false;
        };
        *slot = Some(warm);
        true
    }
}

impl Drop for WarmRefill {
    fn drop(&mut self) {
        let removed = {
            let mut pool = warm_streams();
            // A taken stream releases the slot immediately. Its old timer
            // must not remove a newer reservation or stream for the same key.
            if pool
                .slots
                .get_key_value(self.key.as_ref())
                .is_some_and(|(owner, _)| Arc::ptr_eq(owner, &self.key))
            {
                pool.slots.remove(self.key.as_ref())
            } else {
                None
            }
        };
        drop(removed);
    }
}

/// Prepares a spare after a successful upgrade with demonstrated repeat demand.
/// Only the destination URI is copied; no request header reaches a warm stream.
pub(super) fn schedule_warm_refill(
    runtime: &Handle,
    key: WarmStreamKey,
    uri: Uri,
    tls_config: &Arc<ClientConfig>,
    tcp_nodelay: TcpNodelay,
) {
    // Move the reservation into the task before its first poll so shutdown
    // releases the slot whether it is pending or has a ready stream.
    let Some(refill) = WarmRefill::reserve(key, tls_config) else {
        return;
    };
    let Ok(target) = Request::builder().uri(uri).body(()) else {
        return;
    };
    let route = refill.key.route.clone();
    let tls_config = Arc::clone(tls_config);
    runtime.spawn(async move {
        let Ok(Ok(stream)) = tokio::time::timeout(
            WARM_STREAM_REFILL_TIMEOUT,
            connect_routed_stream(&target, &tls_config, route, tcp_nodelay, None),
        )
        .await
        else {
            return;
        };
        let ready_at = Instant::now();
        let (consumed, taken) = oneshot::channel();
        if !refill.publish(WarmStream {
            stream,
            ready_at,
            consumed,
            _tls_config: tls_config,
        }) {
            return;
        }
        // Expiry and runtime shutdown still drop the exact slot. Claiming it closes the
        // sender, so the owner no longer sleeps for the original lifetime of the spare.
        let _ = timeout_at(ready_at + WARM_STREAM_MAX_AGE, taken).await;
    });
}
