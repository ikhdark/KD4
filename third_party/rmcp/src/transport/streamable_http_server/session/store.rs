use std::pin::Pin;

use futures::Stream;
use tokio_util::sync::CancellationToken;

use crate::{
    model::InitializeRequestParams, transport::common::server_side_http::ServerSseMessage,
};

/// An opaque identifier for a persisted SSE event.
pub type EventId = String;

/// An opaque identifier for an SSE stream.
pub type StreamId = String;

/// A stream of persisted SSE events in delivery order.
pub type EventStream = Pin<Box<dyn Stream<Item = ServerSseMessage> + Send + Sync + 'static>>;

/// Type alias for boxed event store errors.
pub type EventStoreError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Persistent storage for resumable Streamable HTTP events.
///
/// Implementations typically use a database or distributed log shared by all
/// server instances. Event IDs must be globally unique across all streams, and
/// events must be committed before [`EventStore::store_event`] returns so the
/// returned ID is safe to send to a client.
#[async_trait::async_trait]
pub trait EventStore: Send + Sync + 'static {
    /// Persist an event and return the opaque ID clients should receive.
    ///
    /// The store assigns a globally unique ID and must retain its association
    /// with `stream_id` so a later replay only returns events from that stream.
    /// The caller may drop this future on server shutdown. A commit racing with
    /// cancellation may persist an event whose ID was never sent.
    async fn store_event(
        &self,
        stream_id: &str,
        event: &ServerSseMessage,
    ) -> Result<EventId, EventStoreError>;

    /// Return events strictly after `last_event_id` in delivery order.
    ///
    /// Implementations must locate the stream from the globally unique event
    /// ID and yield only later events from that stream, with their originally
    /// assigned event IDs. Use an `std::io::Error` with kind `NotFound` for an
    /// unknown or expired cursor so the stateless HTTP adapter can distinguish
    /// an unavailable cursor from a retryable backend failure.
    ///
    /// A finite stream enables reconnect-and-poll behavior. Implementations
    /// backed by a distributed log may keep the stream open to deliver new
    /// events as they are appended by any server instance.
    async fn replay_events_after(
        &self,
        last_event_id: &str,
    ) -> Result<EventStream, EventStoreError>;

    /// Commit a stateful event with its session and stream identity.
    ///
    /// Store both identities with the opaque event ID. The unscoped methods are
    /// for stateless streams and cannot authorize stateful replay.
    async fn store_session_event(
        &self,
        _session_id: &str,
        _stream_id: &str,
        _event: &ServerSseMessage,
    ) -> Result<EventId, EventStoreError> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "event store does not support session-bound persistence",
        ).into())
    }

    /// Replay only events after the cursor in its owning session and stream.
    ///
    /// Verify the cursor's session before returning any stream, and use NotFound
    /// for a cursor that is unknown, expired, or outside the requested session.
    /// Use Unsupported if session-bound replay cannot be provided. The local
    /// session manager treats other store errors as retryable backend failures.
    /// The default never falls back to unscoped replay.
    async fn replay_session_events_after(
        &self,
        _session_id: &str,
        _last_event_id: &str,
    ) -> Result<EventStream, EventStoreError> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "event store does not support session-bound replay",
        ).into())
    }
}

impl std::fmt::Debug for dyn EventStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<EventStore>")
    }
}

/// State persisted to an external store for cross-instance session recovery.
///
/// When a client reconnects to a different server instance, the new instance
/// loads this state to transparently replay the `initialize` handshake without
/// the client needing to re-initialize.
#[non_exhaustive]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionState {
    /// Parameters from the client's original `initialize` request.
    pub initialize_params: InitializeRequestParams,
}

impl SessionState {
    pub fn new(initialize_params: InitializeRequestParams) -> Self {
        Self { initialize_params }
    }
}

/// Type alias for boxed session store errors.
pub type SessionStoreError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A live durable session and the revocation observer registered with its load.
#[derive(Debug, Clone)]
pub struct SessionLease {
    /// Stored initialization state.
    pub state: SessionState,
    /// Cancelled by the store when this record is revoked or can no longer
    /// be observed reliably. Dropping or cancelling a worker is not a revoke.
    pub revoked: CancellationToken,
}

impl SessionLease {
    pub fn new(state: SessionState, revoked: CancellationToken) -> Self {
        Self { state, revoked }
    }
}

/// Pluggable external session store for cross-instance recovery.
///
/// The backing store must serialize live loads and revocation for each
/// session ID. Subscribe as part of a successful load or create, not as a
/// subsequent best-effort call: a concurrent revoke must either prevent a
/// live load or reach the observer that it returned. Keep the observer
/// connected until the returned token has no consumers or is cancelled.
/// Backend expiry has the same notification obligation as HTTP DELETE; if
/// observation fails and cannot safely be resumed, cancel the affected tokens.
///
/// A successful revoke is durable before it returns. It must cause all
/// processes' existing observers to cancel, but does not wait for remote
/// handlers to finish unwinding. Normal worker exit does not revoke state.
/// Session IDs must not be reused by callers.
///
/// Implementations migrating from the previous split `load`/`delete` API
/// must provide a real atomic revoke and a loss-safe watcher; reading and
/// then issuing a separate delete does not satisfy this contract.
///
/// # Example (in-memory, for testing one process only)
///
/// ```rust,ignore
/// use std::collections::{HashMap, hash_map::Entry};
/// use tokio::sync::Mutex;
/// use tokio_util::sync::CancellationToken;
/// use rmcp::transport::streamable_http_server::session::{
///     SessionLease, SessionState, SessionStore, SessionStoreError,
/// };
///
/// #[derive(Default)]
/// struct InMemoryStore(Mutex<HashMap<String, SessionLease>>);
///
/// #[async_trait::async_trait]
/// impl SessionStore for InMemoryStore {
///     async fn load(&self, id: &str) -> Result<Option<SessionLease>, SessionStoreError> {
///         Ok(self.0.lock().await.get(id).cloned())
///     }
///     async fn store(
///         &self,
///         id: &str,
///         state: &SessionState,
///     ) -> Result<CancellationToken, SessionStoreError> {
///         match self.0.lock().await.entry(id.to_owned()) {
///             Entry::Vacant(entry) => {
///                 let revoked = CancellationToken::new();
///                 entry.insert(SessionLease::new(state.clone(), revoked.clone()));
///                 Ok(revoked)
///             }
///             Entry::Occupied(_) => Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into()),
///         }
///     }
///     async fn revoke(&self, id: &str) -> Result<bool, SessionStoreError> {
///         let mut sessions = self.0.lock().await;
///         if let Some(lease) = sessions.remove(id) {
///             lease.revoked.cancel();
///             Ok(true)
///         } else {
///             Ok(false)
///         }
///     }
/// }
/// ```
#[async_trait::async_trait]
pub trait SessionStore: Send + Sync + 'static {
    /// Atomically load a live session and register its revocation observer.
    /// Absent, expired or revoked records return `Ok(None)`.
    async fn load(&self, session_id: &str) -> Result<Option<SessionLease>, SessionStoreError>;

    /// Commit a new session and register its initial worker's revocation
    /// observer. Do not overwrite a live record.
    async fn store(
        &self,
        session_id: &str,
        state: &SessionState,
    ) -> Result<CancellationToken, SessionStoreError>;

    /// Atomically mark the session unavailable and signal its observers.
    /// Return true only for the call that revokes a live session; false
    /// means absent or already revoked. Failures are not acknowledged as
    /// successful deletion.
    async fn revoke(&self, session_id: &str) -> Result<bool, SessionStoreError>;
}
