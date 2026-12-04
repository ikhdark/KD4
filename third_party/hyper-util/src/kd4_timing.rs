//! Bounded, optional transport facts. No addresses, headers or payloads.
//! Context uses weak observers: pooled sockets and executor tasks must not keep
//! a request, turn or telemetry owner alive. Connection-scoped rows are not
//! an attribution of multiplexed traffic to the initiating request.
#![allow(missing_docs)]
use std::sync::{Arc, Weak};
#[cfg(not(target_has_atomic = "64"))]
use std::sync::Mutex;
#[cfg(target_has_atomic = "64")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Clone, Debug)]
pub struct Event {
    pub phase: &'static str,
    pub started_at: Instant,
    pub completed_at: Instant,
    pub wire_bytes: Option<u64>,
    pub connection_id: u64,
    /// True for connection-owned setup and socket events, not request-scoped spans.
    pub connection_scoped: bool,
    pub outcome: &'static str,
}
/// Invoked synchronously on transport paths; keep callbacks short and nonblocking.
/// Observer panics are contained with unwind-enabled builds. No callbacks run
/// during unwinding.
pub type Observer = Arc<dyn Fn(Event) + Send + Sync>;

#[derive(Clone)]
pub struct Context {
    observer: Weak<dyn Fn(Event) + Send + Sync>,
    connection_id: u64,
}
impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransportContext")
            .field("connection_id", &self.connection_id)
            .finish()
    }
}
tokio::task_local! { static CURRENT: Option<Context>; }
pub fn current() -> Option<Context> {
    CURRENT.try_with(Clone::clone).ok().flatten()
}
pub async fn scope<F: std::future::Future>(context: Option<Context>, future: F) -> F::Output {
    CURRENT.scope(context, future).await
}
pub fn request(observer: &Observer) -> Context {
    Context {
        observer: Arc::downgrade(observer),
        connection_id: 0,
    }
}
pub fn connection() -> Option<Context> {
    static NEXT: ConnectionIds = ConnectionIds::new(1);
    let mut context = current()?;
    context.connection_id = NEXT.take()?;
    Some(context)
}

#[cfg(target_has_atomic = "64")]
struct ConnectionIds(AtomicU64);
#[cfg(not(target_has_atomic = "64"))]
struct ConnectionIds(Mutex<u64>);

impl ConnectionIds {
    const fn new(first: u64) -> Self {
        #[cfg(target_has_atomic = "64")]
        return Self(AtomicU64::new(first));
        #[cfg(not(target_has_atomic = "64"))]
        return Self(Mutex::new(first));
    }

    // Exhaustion fails closed; never wrap into a reused connection identity.
    #[cfg(target_has_atomic = "64")]
    fn take(&self) -> Option<u64> {
        let mut id = self.0.load(Ordering::Relaxed);
        loop {
            let next = id.checked_add(1)?;
            match self.0.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Some(id),
                Err(observed) => id = observed,
            }
        }
    }

    #[cfg(not(target_has_atomic = "64"))]
    fn take(&self) -> Option<u64> {
        let mut next = self.0.lock().ok()?;
        let id = *next;
        *next = next.checked_add(1)?;
        Some(id)
    }
}
pub struct Span {
    context: Option<Context>,
    phase: &'static str,
    started: Option<Instant>,
}
impl Span {
    pub fn start(phase: &'static str) -> Self {
        let context = current().filter(|context| context.observer.strong_count() != 0);
        let started = context.as_ref().map(|_| Instant::now());
        Self {
            context,
            phase,
            started,
        }
    }
    pub fn finish(mut self, success: bool) {
        self.close(if success { "success" } else { "failed" });
    }
    fn close(&mut self, outcome: &'static str) {
        if let (Some(context), Some(start)) = (&self.context, self.started.take()) {
            context.emit(self.phase, start, None, outcome);
        }
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        self.close("abandoned");
    }
}
impl Context {
    fn emit(
        &self,
        phase: &'static str,
        start: Instant,
        bytes: Option<u64>,
        outcome: &'static str,
    ) {
        // Do not run caller code while an unrelated panic is unwinding through
        // transport destructors. Telemetry must not change the transport result.
        if std::thread::panicking() {
            return;
        }
        if let Some(observer) = self.observer.upgrade() {
            let event = Event {
                phase,
                started_at: start,
                completed_at: Instant::now(),
                wire_bytes: bytes,
                connection_id: self.connection_id,
                connection_scoped: self.connection_id != 0,
                outcome,
            };
            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                observer(event);
            })) {
                // A custom panic payload can itself panic when dropped.
                if let Err(second) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    drop(payload);
                })) {
                    std::mem::forget(second);
                }
            }
        }
    }
}

const SOCKET_EVENT_LIMIT: u16 = 64;

/// This adapter is installed only directly around the raw TCP socket.
/// A direction's wait episode runs from its first poll to a ready result or
/// socket drop. The underlying poll interface cannot observe cancellation of
/// an individual outer future, so these are not per-operation latencies.
#[derive(Debug)]
pub struct Wire {
    context: Context,
    read_started: Option<Instant>,
    write_started: Option<Instant>,
    emitted: u16,
}
impl Wire {
    pub fn new() -> Option<Self> {
        Some(Self {
            context: current().filter(|context| context.connection_id != 0)?,
            read_started: None,
            write_started: None,
            emitted: 0,
        })
    }
    pub fn begin(&mut self, read: bool) {
        if self.emitted > SOCKET_EVENT_LIMIT || self.context.observer.strong_count() == 0 {
            return;
        }
        let slot = if read {
            &mut self.read_started
        } else {
            &mut self.write_started
        };
        slot.get_or_insert_with(Instant::now);
    }
    pub fn end(&mut self, read: bool, result: &std::task::Poll<std::io::Result<usize>>) {
        let std::task::Poll::Ready(result) = result else {
            return;
        };
        let start = if read {
            self.read_started.take()
        } else {
            self.write_started.take()
        };
        if let Some(start) = start {
            self.record(
                if read { "socket_read" } else { "socket_write" },
                start,
                result.as_ref().ok().map(|count| *count as u64),
                if result.is_ok() { "success" } else { "failed" },
            );
        }
    }

    fn record(
        &mut self,
        phase: &'static str,
        start: Instant,
        bytes: Option<u64>,
        outcome: &'static str,
    ) {
        // Read and write may both be pending when the last row is consumed.
        // Completions and abandonments share one cap and one overflow marker.
        if self.emitted > SOCKET_EVENT_LIMIT {
            return;
        }
        let overflow = self.emitted == SOCKET_EVENT_LIMIT;
        self.emitted += 1;
        if overflow {
            self.context.emit(
                "socket_capture_overflow",
                start,
                None,
                "retention_limit",
            );
        } else {
            self.context.emit(phase, start, bytes, outcome);
        }
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        for (phase, start) in [
            ("socket_read", self.read_started.take()),
            ("socket_write", self.write_started.take()),
        ] {
            if let Some(start) = start {
                self.record(phase, start, None, "abandoned");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, atomic::AtomicUsize, atomic::Ordering};

    fn collect() -> (Observer, Arc<Mutex<Vec<Event>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::clone(&events);
        let observer = Arc::new(move |event| output.lock().unwrap().push(event));
        (observer, events)
    }

    #[test]
    fn connection_ids_are_unique_and_do_not_wrap() {
        let ids = ConnectionIds::new(u64::MAX - 32);
        let mut taken = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| (0..5).filter_map(|_| ids.take()).collect::<Vec<_>>()))
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        taken.sort_unstable();
        assert_eq!(taken, (u64::MAX - 32..u64::MAX).collect::<Vec<_>>());
        assert_eq!(ids.take(), None);
    }

    #[test]
    fn distinguishes_request_spans_connection_spans_and_socket_episodes() {
        let (observer, events) = collect();
        CURRENT.sync_scope(Some(request(&observer)), || {
            Span::start("request").finish(true);
            assert!(Wire::new().is_none());
            let context = connection().unwrap();
            let id = context.connection_id;
            CURRENT.sync_scope(Some(context), || {
                Span::start("tcp_connect").finish(true);
                let mut wire = Wire::new().unwrap();
                wire.begin(true);
                let start = wire.read_started.unwrap();
                wire.end(true, &std::task::Poll::Pending);
                wire.begin(true);
                wire.end(true, &std::task::Poll::Ready(Ok(7)));
                wire.begin(false);
                drop(wire);

                let events = events.lock().unwrap();
                assert_eq!(events.len(), 4);
                assert!(!events[0].connection_scoped);
                assert_eq!(events[0].connection_id, 0);
                assert!(events[1..].iter().all(|e| e.connection_scoped && e.connection_id == id));
                assert_eq!(events[1].phase, "tcp_connect");
                assert_eq!(events[2].started_at, start);
                assert_eq!(events[2].wire_bytes, Some(7));
                assert_eq!(events[3].outcome, "abandoned");
            });
        });
    }

    #[test]
    fn observer_panic_is_contained_and_callback_is_skipped_during_unwind() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let observer: Observer = Arc::new(move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
            panic!("observer failed");
        });
        CURRENT.sync_scope(Some(request(&observer)), || {
            let context = connection().unwrap();
            CURRENT.sync_scope(Some(context), || {
                Span::start("tcp_connect").finish(true);
                drop(Span::start("tls_handshake"));
                assert_eq!(calls.load(Ordering::Relaxed), 2);

                let result = std::panic::catch_unwind(|| {
                    let _span = Span::start("tls_handshake");
                    let mut wire = Wire::new().unwrap();
                    wire.begin(true);
                    panic!("application failed");
                });
                assert_eq!(
                    result.unwrap_err().downcast_ref::<&str>(),
                    Some(&"application failed"),
                );
                assert_eq!(calls.load(Ordering::Relaxed), 2);
            });
        });
    }

    #[test]
    fn raw_socket_cap_and_weak_ownership_are_preserved() {
        let (observer, events) = collect();
        let context = CURRENT.sync_scope(Some(request(&observer)), connection).unwrap();
        let mut wire = CURRENT.sync_scope(Some(context), || Wire::new().unwrap());
        for _ in 0..SOCKET_EVENT_LIMIT + 2 {
            wire.begin(true);
            wire.end(true, &std::task::Poll::Ready(Ok(1)));
        }
        let rows = events.lock().unwrap();
        assert_eq!(rows.len(), SOCKET_EVENT_LIMIT as usize + 1);
        assert_eq!(rows.last().unwrap().phase, "socket_capture_overflow");
        drop(rows);
        let weak = Arc::downgrade(&observer);
        drop(observer);
        assert!(weak.upgrade().is_none());
        drop(wire);
    }
}
