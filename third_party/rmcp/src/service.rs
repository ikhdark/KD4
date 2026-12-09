use std::{borrow::Cow, sync::OnceLock};

use futures::FutureExt;
#[cfg(not(feature = "local"))]
use futures::future::BoxFuture;
#[cfg(feature = "local")]
use futures::future::LocalBoxFuture;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Conditional Send helpers
//
// `MaybeSend`       – supertrait alias: `Send + Sync` without `local`, empty with `local`
// `MaybeSendFuture` – future bound alias: `Send` without `local`, empty with `local`
// `MaybeBoxFuture`  – boxed future type: `BoxFuture` without `local`, `LocalBoxFuture` with `local`
// ---------------------------------------------------------------------------

#[cfg(not(feature = "local"))]
#[doc(hidden)]
pub trait MaybeSend: Send + Sync {}
#[cfg(not(feature = "local"))]
impl<T: Send + Sync> MaybeSend for T {}

#[cfg(feature = "local")]
#[doc(hidden)]
pub trait MaybeSend {}
#[cfg(feature = "local")]
impl<T> MaybeSend for T {}

#[cfg(not(feature = "local"))]
#[doc(hidden)]
pub trait MaybeSendFuture: Send {}
#[cfg(not(feature = "local"))]
impl<T: Send> MaybeSendFuture for T {}

#[cfg(feature = "local")]
#[doc(hidden)]
pub trait MaybeSendFuture {}
#[cfg(feature = "local")]
impl<T> MaybeSendFuture for T {}

#[cfg(not(feature = "local"))]
pub(crate) type MaybeBoxFuture<'a, T> = BoxFuture<'a, T>;
#[cfg(feature = "local")]
pub(crate) type MaybeBoxFuture<'a, T> = LocalBoxFuture<'a, T>;

#[cfg(feature = "server")]
use crate::model::ClientNotification;
#[cfg(feature = "server")]
use crate::model::ServerJsonRpcMessage;
#[cfg(feature = "client")]
use crate::model::ServerNotification;
use crate::{
    error::ErrorData as McpError,
    model::{
        CancelledNotification, CancelledNotificationParam, ClientCapabilities, Extensions,
        GetExtensions, GetMeta, Implementation, JsonRpcError, JsonRpcMessage, JsonRpcNotification,
        JsonRpcRequest, JsonRpcResponse, NotificationMetaObject, NumberOrString, ProgressToken,
        ProtocolVersion, RequestId, RequestMetaObject,
    },
    transport::{DynamicTransportError, IntoTransport, Transport},
};
#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
pub use client::*;
#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
pub use server::*;
#[cfg(feature = "tower")]
mod tower;
use tokio_util::sync::{CancellationToken, DropGuard};
#[cfg(feature = "tower")]
pub use tower::*;
use tracing::{Instrument as _, instrument};
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ServiceError {
    #[error("Mcp error: {0}")]
    McpError(McpError),
    #[error("Transport send error: {0}")]
    TransportSend(#[source] DynamicTransportError),
    #[error("Transport closed")]
    TransportClosed,
    #[error("Unexpected response type")]
    UnexpectedResponse,
    #[error("subscription consumer lagged behind its {capacity}-message buffer")]
    SubscriptionLagged { capacity: usize },
    #[error("task cancelled for reason {}", reason.as_deref().unwrap_or("<unknown>"))]
    Cancelled { reason: Option<String> },
    #[error("request timeout after {}", crate::time::Iso8601Duration(*timeout))]
    Timeout { timeout: Duration },
    /// The peer kept returning `input_required` beyond the configured round cap.
    #[error("input_required did not complete within {max_rounds} MRTR rounds")]
    InputRequiredRoundsExceeded { max_rounds: usize },
    /// A `list_all_*` walk kept returning a cursor beyond the configured page cap.
    #[error("listing did not finish within {max_pages} pages")]
    ListPaginationExceeded { max_pages: usize },
}

impl ServiceError {
    /// The `WWW-Authenticate` challenge from the 401/403 the transport hit
    /// while sending a request, if that is why the request failed.
    ///
    /// This is the counterpart of `ClientInitializeError::auth_challenge` for
    /// requests made after initialization, for example when a token is revoked
    /// or expires during a session.
    #[cfg(feature = "transport-streamable-http-client")]
    pub fn auth_challenge(&self) -> Option<&str> {
        use crate::transport::streamable_http_client::{AuthRequiredError, InsufficientScopeError};

        let Self::TransportSend(error) = self else {
            return None;
        };
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error.error.as_ref());
        while let Some(current) = source {
            if let Some(auth_required) = current.downcast_ref::<AuthRequiredError>() {
                return Some(&auth_required.www_authenticate_header);
            }
            if let Some(insufficient_scope) = current.downcast_ref::<InsufficientScopeError>() {
                return Some(&insufficient_scope.www_authenticate_header);
            }
            source = current.source();
        }
        None
    }

    /// Returns whether the request failed because authorization is required.
    ///
    /// This covers both missing or expired local OAuth authorization and an HTTP
    /// authorization challenge from the MCP server.
    #[cfg(feature = "client")]
    pub fn is_authorization_required(&self) -> bool {
        match self {
            Self::TransportSend(error) => error.is_authorization_required(),
            _ => false,
        }
    }
}

trait TransferObject:
    std::fmt::Debug + Clone + serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static
{
}

impl<T> TransferObject for T where
    T: std::fmt::Debug
        + serde::Serialize
        + serde::de::DeserializeOwned
        + Send
        + Sync
        + 'static
        + Clone
{
}

#[allow(private_bounds, reason = "there's no the third implementation")]
pub trait ServiceRole: std::fmt::Debug + Send + Sync + 'static + Copy + Clone {
    type Req: TransferObject + GetMeta<Metadata = RequestMetaObject> + GetExtensions;
    type Resp: TransferObject;
    type Not: TryInto<CancelledNotification, Error = Self::Not>
        + From<CancelledNotification>
        + TransferObject;
    type PeerReq: TransferObject + GetMeta<Metadata = RequestMetaObject> + GetExtensions;
    type PeerResp: TransferObject;
    type PeerNot: TryInto<CancelledNotification, Error = Self::PeerNot>
        + From<CancelledNotification>
        + TransferObject
        + GetMeta<Metadata = NotificationMetaObject>
        + GetExtensions;
    type InitializeError;
    const IS_CLIENT: bool;
    type Info: TransferObject;
    type PeerInfo: TransferObject;
    #[doc(hidden)]
    fn configure_direct_peer(_peer: &Peer<Self>, _info: &Self::Info) {}
    #[doc(hidden)]
    fn peer_cancelled_params(_notification: &Self::PeerNot) -> Option<&CancelledNotificationParam> {
        None
    }
    #[doc(hidden)]
    fn cancelled_params(_notification: &Self::Not) -> Option<&CancelledNotificationParam> {
        None
    }
    #[doc(hidden)]
    fn peer_cancels_subscriptions(_peer: &Peer<Self>) -> bool {
        false
    }
    #[doc(hidden)]
    fn is_subscription_request(_request: &Self::Req) -> bool {
        false
    }
    /// Invalidate any response cache affected by an inbound peer notification.
    ///
    /// The serve loop calls this for every notification *before* subscription
    /// routing, so cache invalidation still runs when a notification is
    /// delivered through a `listen` subscription channel rather than the
    /// [`Service::handle_notification`] callbacks.
    #[doc(hidden)]
    fn invalidate_response_cache(
        _peer: &Peer<Self>,
        _notification: &Self::PeerNot,
    ) -> impl Future<Output = ()> + MaybeSendFuture {
        async {}
    }

    /// Rejects outbound requests when the negotiated protocol forbids this role
    /// from sending any.
    #[doc(hidden)]
    fn enforce_outbound_request(_peer: &Peer<Self>) -> Result<(), ServiceError> {
        Ok(())
    }

    /// SEP-2260 says clients receiving a server-to-client request with no
    /// associated outbound request should reject it with invalid params. An
    /// error return is sent back to the peer instead of dispatching to the
    /// handler.
    #[doc(hidden)]
    fn enforce_peer_request_association(
        _peer_request: &Self::PeerReq,
        _peer_info: Option<&Self::PeerInfo>,
        _association: PeerRequestAssociation,
    ) -> Result<(), McpError> {
        Ok(())
    }
}

/// How an inbound peer request relates to this side's in-flight outbound
/// requests (SEP-2260).
///
/// SEP-2260 defines no wire field for association, so only stream-separating
/// transports (streamable HTTP) can observe it; other transports yield
/// [`Self::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "intentionally exhaustive")]
pub enum PeerRequestAssociation {
    /// Arrived on the response stream of an in-flight outbound request.
    Associated,
    /// Arrived on a stream tied to no in-flight outbound request (e.g. the
    /// streamable HTTP standalone GET stream).
    Unassociated,
    /// The transport cannot distinguish streams; only the coarse in-flight
    /// signal is available.
    Unknown { has_pending_outbound_request: bool },
}

pub(crate) fn uses_legacy_lifecycle(
    protocol_version: Option<&ProtocolVersion>,
    uses_discover_lifecycle: bool,
) -> bool {
    !uses_discover_lifecycle && protocol_version.is_none_or(ProtocolVersion::has_initialize)
}

pub(crate) fn peer_request_association<Req: crate::model::GetExtensions, V>(
    request: &Req,
    local_responder_pool: &std::collections::HashMap<RequestId, V>,
) -> PeerRequestAssociation {
    match request.extensions().get::<InboundStreamOrigin>() {
        None => PeerRequestAssociation::Unknown {
            has_pending_outbound_request: !local_responder_pool.is_empty(),
        },
        Some(InboundStreamOrigin::Unassociated) => PeerRequestAssociation::Unassociated,
        Some(InboundStreamOrigin::OutboundRequest(id)) => {
            if local_responder_pool.contains_key(id) {
                PeerRequestAssociation::Associated
            } else {
                PeerRequestAssociation::Unassociated
            }
        }
    }
}

tokio::task_local! {
    pub(crate) static ORIGINATING_REQUEST: RequestId;
    /// The protocol version the originating request names in its `_meta`.
    pub(crate) static ORIGINATING_PROTOCOL_VERSION: Option<ProtocolVersion>;
}

/// The protocol version named by the request the current handler is serving,
/// if any. Like [`ORIGINATING_REQUEST`], it does not cross `tokio::spawn`.
#[cfg(feature = "server")]
pub(crate) fn originating_protocol_version() -> Option<ProtocolVersion> {
    ORIGINATING_PROTOCOL_VERSION
        .try_with(Clone::clone)
        .ok()
        .flatten()
}

/// Marker in an outbound request's non-serialized [`Extensions`] identifying
/// the in-flight peer request it was issued from (SEP-2260). Attached for both
/// roles whenever a request is sent from within a request handler; the
/// streamable HTTP server reads it to deliver server-initiated requests on the
/// originating request's SSE stream. Never on the wire (SEP-2260 defines no
/// wire field), so session managers that serialize messages between processes
/// lose it and such requests fall back to the standalone stream with a warning.
/// The association is task-local and does not cross `tokio::spawn`, so use the
/// task manager for long-running work.
///
/// The client receive-side mirror is [`InboundStreamOrigin`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(clippy::exhaustive_structs, reason = "intentionally exhaustive")]
pub struct OriginatingRequestId(pub RequestId);

/// Marker in an inbound request's non-serialized [`Extensions`] recording
/// which HTTP response stream it arrived on: the receive-side mirror of
/// [`OriginatingRequestId`]. Never on the wire (SEP-2260 defines no wire
/// field); when absent, the coarse in-flight check applies.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "intentionally exhaustive")]
pub enum InboundStreamOrigin {
    /// The standalone GET stream, or a POST response stream not tied to an
    /// outbound request.
    Unassociated,
    /// The SSE response stream of the POST that carried this outbound request.
    OutboundRequest(RequestId),
}

pub type TxJsonRpcMessage<R> =
    JsonRpcMessage<<R as ServiceRole>::Req, <R as ServiceRole>::Resp, <R as ServiceRole>::Not>;
pub type RxJsonRpcMessage<R> = JsonRpcMessage<
    <R as ServiceRole>::PeerReq,
    <R as ServiceRole>::PeerResp,
    <R as ServiceRole>::PeerNot,
>;

#[cfg(not(feature = "local"))]
pub trait Service<R: ServiceRole>: Send + Sync + 'static {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> impl Future<Output = Result<R::Resp, McpError>> + MaybeSendFuture + '_;
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_;
    fn get_info(&self) -> R::Info;
    /// The protocol versions this service can speak, bounding what `initialize`
    /// negotiation may agree to.
    ///
    /// Servers normally override
    /// [`ServerHandler::supported_protocol_versions`] instead of this method;
    /// the blanket `Service` impl forwards to it. This method exists so the
    /// transport and handshake layers, which see only a `Service`, can read the
    /// list and avoid agreeing to a version the server cannot serve.
    ///
    /// [`ServerHandler::supported_protocol_versions`]: crate::handler::server::ServerHandler::supported_protocol_versions
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }
}

#[cfg(feature = "local")]
pub trait Service<R: ServiceRole>: 'static {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> impl Future<Output = Result<R::Resp, McpError>> + MaybeSendFuture + '_;
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_;
    fn get_info(&self) -> R::Info;
    /// The protocol versions this service can speak.
    ///
    /// See the non-`local` variant of this trait for details.
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }
}

pub trait ServiceExt<R: ServiceRole>: Service<R> + Sized {
    /// Convert this service to a dynamic boxed service
    ///
    /// This could be very helpful when you want to store the services in a collection
    fn into_dyn(self) -> Box<dyn DynService<R>> {
        Box::new(self)
    }
    /// Initialize the protocol over `transport` and return a running service.
    ///
    /// On a server, this waits for peer input that establishes a protocol
    /// lifecycle, such as a legacy `initialize` request. A stdio server normally
    /// runs as a child process of an MCP client; starting it in a terminal with
    /// no protocol input leaves this future pending.
    ///
    /// Once this returns, the service handles messages in the background and
    /// other asynchronous work can run. Use [`RunningService::waiting`] to wait
    /// for shutdown or [`RunningService::cancel`] to stop the running service.
    /// Use [`Self::serve_with_ct`] to supply a cancellation token during startup.
    fn serve<T, E, A>(
        self,
        transport: T,
    ) -> impl Future<Output = Result<RunningService<R, Self>, R::InitializeError>> + MaybeSendFuture
    where
        T: IntoTransport<R, E, A>,
        E: std::error::Error + Send + Sync + 'static,
        Self: Sized,
    {
        Self::serve_with_ct(self, transport, Default::default())
    }
    /// Initialize and run the service with the supplied cancellation token.
    ///
    /// Like [`Self::serve`], this waits for protocol initialization before
    /// returning a [`RunningService`]. Cancelling `ct` interrupts initialization
    /// or signals shutdown of the running service.
    ///
    /// Transport shutdown can have additional constraints: Tokio's standard
    /// input uses a blocking read that cancellation cannot interrupt. See
    /// <https://docs.rs/tokio/latest/tokio/io/fn.stdin.html>.
    fn serve_with_ct<T, E, A>(
        self,
        transport: T,
        ct: CancellationToken,
    ) -> impl Future<Output = Result<RunningService<R, Self>, R::InitializeError>> + MaybeSendFuture
    where
        T: IntoTransport<R, E, A>,
        E: std::error::Error + Send + Sync + 'static,
        Self: Sized;
}

impl<R: ServiceRole> Service<R> for Box<dyn DynService<R>> {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> impl Future<Output = Result<R::Resp, McpError>> + MaybeSendFuture + '_ {
        DynService::handle_request(self.as_ref(), request, context)
    }

    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        DynService::handle_notification(self.as_ref(), notification, context)
    }

    fn get_info(&self) -> R::Info {
        DynService::get_info(self.as_ref())
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        DynService::supported_protocol_versions(self.as_ref())
    }
}

#[cfg(not(feature = "local"))]
pub trait DynService<R: ServiceRole>: Send + Sync {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> MaybeBoxFuture<'_, Result<R::Resp, McpError>>;
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> MaybeBoxFuture<'_, Result<(), McpError>>;
    fn get_info(&self) -> R::Info;
    /// See [`Service::supported_protocol_versions`].
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }
}

#[cfg(feature = "local")]
pub trait DynService<R: ServiceRole> {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> MaybeBoxFuture<'_, Result<R::Resp, McpError>>;
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> MaybeBoxFuture<'_, Result<(), McpError>>;
    fn get_info(&self) -> R::Info;
    /// See [`Service::supported_protocol_versions`].
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }
}

impl<R: ServiceRole, S: Service<R>> DynService<R> for S {
    fn handle_request(
        &self,
        request: R::PeerReq,
        context: RequestContext<R>,
    ) -> MaybeBoxFuture<'_, Result<R::Resp, McpError>> {
        Box::pin(self.handle_request(request, context))
    }
    fn handle_notification(
        &self,
        notification: R::PeerNot,
        context: NotificationContext<R>,
    ) -> MaybeBoxFuture<'_, Result<(), McpError>> {
        Box::pin(self.handle_notification(notification, context))
    }
    fn get_info(&self) -> R::Info {
        self.get_info()
    }
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Service::supported_protocol_versions(self)
    }
}

use std::{
    collections::{HashMap, VecDeque},
    ops::Deref,
    sync::{Arc, Mutex, PoisonError, atomic::AtomicU64},
    time::Duration,
};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

pub trait RequestIdProvider: Send + Sync + 'static {
    fn next_request_id(&self) -> RequestId;
}

pub trait ProgressTokenProvider: Send + Sync + 'static {
    fn next_progress_token(&self) -> ProgressToken;
}

pub type AtomicU32RequestIdProvider = AtomicU32Provider;
pub type AtomicU32ProgressTokenProvider = AtomicU32Provider;

pub(crate) fn remove_pending_request<T>(
    pending_requests: &mut HashMap<RequestId, T>,
    response_id: &RequestId,
) -> Option<T> {
    pending_requests.remove(response_id)
}

#[derive(Debug, Default)]
pub struct AtomicU32Provider {
    id: AtomicU64,
}

impl RequestIdProvider for AtomicU32Provider {
    fn next_request_id(&self) -> RequestId {
        let id = self.id.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Safe conversion: we start at 0 and increment by 1, so we won't overflow i64::MAX in practice
        RequestId::Number(id as i64)
    }
}

impl ProgressTokenProvider for AtomicU32Provider {
    fn next_progress_token(&self) -> ProgressToken {
        let id = self.id.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ProgressToken(NumberOrString::Number(id as i64))
    }
}

#[doc(hidden)]
pub trait ProgressNotificationToken {
    fn progress_token(&self) -> Option<&ProgressToken>;
}

#[cfg(feature = "server")]
impl ProgressNotificationToken for ClientNotification {
    fn progress_token(&self) -> Option<&ProgressToken> {
        match self {
            ClientNotification::ProgressNotification(notification) => {
                Some(&notification.params.progress_token)
            }
            _ => None,
        }
    }
}

#[cfg(feature = "client")]
impl ProgressNotificationToken for ServerNotification {
    fn progress_token(&self) -> Option<&ProgressToken> {
        match self {
            ServerNotification::ProgressNotification(notification) => {
                Some(&notification.params.progress_token)
            }
            _ => None,
        }
    }
}

type Responder<T> = tokio::sync::oneshot::Sender<T>;
struct PendingResponse<T> {
    responder: Responder<T>,
    is_subscription: bool,
    _response_permit: OwnedSemaphorePermit,
}
type PendingResponses<R> =
    HashMap<RequestId, PendingResponse<Result<<R as ServiceRole>::PeerResp, ServiceError>>>;
type ProgressTimeoutWatchers = Arc<Mutex<HashMap<ProgressToken, mpsc::Sender<()>>>>;

#[derive(Debug)]
struct RequestRegistrations<R: ServiceRole> {
    peer: Peer<R>,
    id: RequestId,
    progress_token: Option<ProgressToken>,
    abandoned: CancellationToken,
}

impl<R: ServiceRole> Drop for RequestRegistrations<R> {
    fn drop(&mut self) {
        // Set the flag before locking the response map so that admission
        // cannot race with a dropped caller and leave a response registered.
        self.abandoned.cancel();
        self.peer.pending_responses().remove(&self.id);
        self.peer.unregister_subscription(&self.id);
        if let Some(token) = &self.progress_token {
            self.peer
                .progress_timeout_watchers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(token);
        }
    }
}
type SubscriptionChannel<N> = (mpsc::Sender<N>, usize);
type SubscriptionChannelMap<N> = HashMap<RequestId, SubscriptionChannel<N>>;

/// A handle to a remote request
///
/// You can cancel it by call [`RequestHandle::cancel`] with a reason,
///
/// or wait for response by call [`RequestHandle::await_response`]
#[derive(Debug)]
#[non_exhaustive]
pub struct RequestHandle<R: ServiceRole> {
    pub rx: tokio::sync::oneshot::Receiver<Result<R::PeerResp, ServiceError>>,
    pub options: PeerRequestOptions,
    pub peer: Peer<R>,
    pub id: RequestId,
    pub progress_token: ProgressToken,
    progress_reset_rx: Option<mpsc::Receiver<()>>,
    submitted_at: tokio::time::Instant,
    _registrations: RequestRegistrations<R>,
}

impl<R: ServiceRole> RequestHandle<R> {
    pub const REQUEST_TIMEOUT_REASON: &str = "request timeout";
    pub const REQUEST_MAX_TOTAL_TIMEOUT_REASON: &str = "maximum total timeout exceeded";

    pub async fn await_response(mut self) -> Result<R::PeerResp, ServiceError> {
        let timeout = self.options.timeout;
        let max_total_timeout = self.options.max_total_timeout;
        let reset_timeout_on_progress = self.options.reset_timeout_on_progress;

        match (timeout, max_total_timeout, reset_timeout_on_progress) {
            (Some(timeout), None, false) => match tokio::time::timeout(
                timeout.saturating_sub(self.submitted_at.elapsed()),
                &mut self.rx,
            )
            .await
            {
                Ok(response) => response.map_err(|_| ServiceError::TransportClosed)?,
                Err(_) => {
                    self.send_timeout_cancel_notification(Self::REQUEST_TIMEOUT_REASON);
                    Err(ServiceError::Timeout { timeout })
                }
            },
            (None, None, _) => (&mut self.rx)
                .await
                .map_err(|_| ServiceError::TransportClosed)?,
            _ => {
                self.await_response_with_progress_timeout(
                    timeout,
                    max_total_timeout,
                    reset_timeout_on_progress,
                )
                .await
            }
        }
    }

    fn send_timeout_cancel_notification(&self, reason: &str) {
        self.peer
            .try_cancel_request(self.id.clone(), Some(reason.to_owned()));
    }

    async fn await_response_with_progress_timeout(
        &mut self,
        timeout: Option<Duration>,
        max_total_timeout: Option<Duration>,
        reset_timeout_on_progress: bool,
    ) -> Result<R::PeerResp, ServiceError> {
        let elapsed = self.submitted_at.elapsed();
        let remaining = |timeout: Duration| {
            (
                timeout,
                Box::pin(tokio::time::sleep(timeout.saturating_sub(elapsed))),
            )
        };
        let mut idle_sleep = timeout.map(remaining);
        let mut max_total_sleep = max_total_timeout.map(remaining);

        loop {
            tokio::select! {
                biased;

                response = &mut self.rx => {
                    return response.map_err(|_e| ServiceError::TransportClosed)?;
                }
                _ = async {
                    if let Some((_, sleep)) = idle_sleep.as_mut() {
                        sleep.as_mut().await;
                    }
                }, if idle_sleep.is_some() => {
                    if let Some((timeout, _)) = idle_sleep.as_ref() {
                        self.send_timeout_cancel_notification(Self::REQUEST_TIMEOUT_REASON);
                        return Err(ServiceError::Timeout { timeout: *timeout });
                    }
                }
                _ = async {
                    if let Some((_, sleep)) = max_total_sleep.as_mut() {
                        sleep.as_mut().await;
                    }
                }, if max_total_sleep.is_some() => {
                    if let Some((timeout, _)) = max_total_sleep.as_ref() {
                        self.send_timeout_cancel_notification(Self::REQUEST_MAX_TOTAL_TIMEOUT_REASON);
                        return Err(ServiceError::Timeout { timeout: *timeout });
                    }
                }
                progress = async {
                    match self.progress_reset_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => None,
                    }
                }, if reset_timeout_on_progress && idle_sleep.is_some() && self.progress_reset_rx.is_some() => {
                    if progress.is_some()
                        && let Some((timeout, sleep)) = idle_sleep.as_mut() {
                            sleep.as_mut().reset(tokio::time::Instant::now() + *timeout);
                        }
                }
            }
        }
    }

    /// Cancel this request
    pub async fn cancel(self, reason: Option<String>) -> Result<(), ServiceError> {
        self.peer.unregister_subscription(&self.id);
        let notification = CancelledNotification {
            params: CancelledNotificationParam {
                request_id: Some(self.id.clone()),
                reason,
                meta: None,
            },
            method: crate::model::CancelledNotificationMethod,
            extensions: Default::default(),
        };
        self.peer.send_notification(notification.into()).await
    }
}

#[derive(Debug)]
pub(crate) enum PeerSinkMessage<R: ServiceRole> {
    Request {
        request: R::Req,
        id: RequestId,
        responder: Responder<Result<R::PeerResp, ServiceError>>,
        abandoned: CancellationToken,
        response_permit: OwnedSemaphorePermit,
        send_permit: OwnedSemaphorePermit,
    },
    Notification {
        notification: R::Not,
        responder: Responder<Result<(), ServiceError>>,
        send_permit: OwnedSemaphorePermit,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct ClientRequestMetadata {
    pub protocol_version: ProtocolVersion,
    pub client_info: Implementation,
    pub client_capabilities: ClientCapabilities,
}

/// Per-peer totals for nonblocking request cancellation attempts.
///
/// These counters are collected even without tracing. They are read independently,
/// so an attempt concurrent with the snapshot may or may not be included.
/// A queued notification does not confirm that it was sent or that the peer stopped.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CancellationEnqueueCounts {
    pub queued: u64,
    pub control_capacity: u64,
    pub queue_full: u64,
    pub transport_closed: u64,
}

#[derive(Default)]
struct CancellationEnqueueCounters {
    queued: AtomicU64,
    control_capacity: AtomicU64,
    queue_full: AtomicU64,
    transport_closed: AtomicU64,
}

/// An interface to fetch the remote client or server
///
/// For general purpose, call [`Peer::send_request`] or [`Peer::send_notification`] to send message to remote peer.
///
/// To create a cancellable request, call [`Peer::send_request_with_option`].
pub struct Peer<R: ServiceRole> {
    tx: mpsc::Sender<PeerSinkMessage<R>>,
    request_id_provider: Arc<dyn RequestIdProvider>,
    progress_token_provider: Arc<dyn ProgressTokenProvider>,
    progress_timeout_watchers: ProgressTimeoutWatchers,
    pending_responses: Arc<Mutex<PendingResponses<R>>>,
    response_slots: Arc<Semaphore>,
    send_slots: Arc<Semaphore>,
    control_slots: Arc<Semaphore>,
    cancellation_enqueue_counts: Arc<CancellationEnqueueCounters>,
    handler_slots: Arc<Semaphore>,
    info: Arc<std::sync::RwLock<Option<Arc<R::PeerInfo>>>>,
    client_request_metadata: Arc<OnceLock<ClientRequestMetadata>>,
    inline_protocol_version: Arc<OnceLock<ProtocolVersion>>,
    subscription_channels: Arc<std::sync::RwLock<SubscriptionChannelMap<R::PeerNot>>>,
    #[cfg(feature = "client")]
    response_cache: client::cache::PeerResponseCache<R>,
}

impl<R: Clone + ServiceRole> Clone for Peer<R>
where
    R::PeerInfo: Clone,
{
    fn clone(&self) -> Peer<R> {
        Self {
            tx: self.tx.clone(),
            request_id_provider: self.request_id_provider.clone(),
            progress_token_provider: self.progress_token_provider.clone(),
            progress_timeout_watchers: self.progress_timeout_watchers.clone(),
            pending_responses: self.pending_responses.clone(),
            response_slots: self.response_slots.clone(),
            send_slots: self.send_slots.clone(),
            control_slots: self.control_slots.clone(),
            cancellation_enqueue_counts: self.cancellation_enqueue_counts.clone(),
            handler_slots: self.handler_slots.clone(),
            info: self.info.clone(),
            client_request_metadata: self.client_request_metadata.clone(),
            inline_protocol_version: self.inline_protocol_version.clone(),
            subscription_channels: self.subscription_channels.clone(),
            #[cfg(feature = "client")]
            response_cache: self.response_cache.clone(),
        }
    }
}

impl<R: ServiceRole> std::fmt::Debug for Peer<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerSink")
            .field("tx", &self.tx)
            .field("is_client", &R::IS_CLIENT)
            .finish()
    }
}

type ProxyOutbound<R> = mpsc::Receiver<PeerSinkMessage<R>>;

#[derive(Debug, Default)]
#[non_exhaustive]
pub struct PeerRequestOptions {
    /// Time from submission to response, reset only by matching progress if configured.
    pub timeout: Option<Duration>,
    pub meta: Option<RequestMetaObject>,
    /// Reset the request timeout when a matching progress notification is received.
    pub reset_timeout_on_progress: bool,
    /// Maximum time from submission to response, including admission and regardless of progress.
    pub max_total_timeout: Option<Duration>,
}

impl PeerRequestOptions {
    pub fn no_options() -> Self {
        Self::default()
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout: Some(timeout),
            ..Self::default()
        }
    }

    /// Adds request metadata while preserving any other configured options.
    ///
    /// Explicit values take precedence over discover-lifecycle metadata defaults.
    pub fn with_meta(mut self, meta: RequestMetaObject) -> Self {
        self.meta = Some(meta);
        self
    }

    pub fn reset_timeout_on_progress(mut self) -> Self {
        self.reset_timeout_on_progress = true;
        self
    }

    pub fn with_max_total_timeout(mut self, timeout: Duration) -> Self {
        self.max_total_timeout = Some(timeout);
        self
    }
}

impl<R: ServiceRole> Peer<R> {
    const CLIENT_CHANNEL_BUFFER_SIZE: usize = 1024;
    const MAX_PENDING_RESPONSES: usize = 1024;
    const MAX_OUTBOUND_SENDS: usize = 64;
    const MAX_CANCELLATION_SENDS: usize = 16;
    const MAX_HANDLERS: usize = 128;
    pub(crate) fn new(
        request_id_provider: Arc<dyn RequestIdProvider>,
        peer_info: Option<R::PeerInfo>,
    ) -> (Peer<R>, ProxyOutbound<R>) {
        let (tx, rx) = mpsc::channel(Self::CLIENT_CHANNEL_BUFFER_SIZE);
        (
            Self {
                tx,
                request_id_provider,
                progress_token_provider: Arc::new(AtomicU32ProgressTokenProvider::default()),
                progress_timeout_watchers: Default::default(),
                pending_responses: Default::default(),
                response_slots: Arc::new(Semaphore::new(Self::MAX_PENDING_RESPONSES)),
                send_slots: Arc::new(Semaphore::new(Self::MAX_OUTBOUND_SENDS)),
                control_slots: Arc::new(Semaphore::new(Self::MAX_CANCELLATION_SENDS)),
                cancellation_enqueue_counts: Default::default(),
                handler_slots: Arc::new(Semaphore::new(Self::MAX_HANDLERS)),
                info: Arc::new(std::sync::RwLock::new(peer_info.map(Arc::new))),
                client_request_metadata: Default::default(),
                inline_protocol_version: Default::default(),
                subscription_channels: Default::default(),
                #[cfg(feature = "client")]
                response_cache: Default::default(),
            },
            rx,
        )
    }
    fn pending_responses(&self) -> std::sync::MutexGuard<'_, PendingResponses<R>> {
        self.pending_responses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn reserve(&self, slots: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ServiceError> {
        tokio::select! {
            biased;
            _ = self.tx.closed() => Err(ServiceError::TransportClosed),
            permit = slots.clone().acquire_owned() => permit.map_err(|_| ServiceError::TransportClosed),
        }
    }

    pub async fn send_notification(&self, notification: R::Not) -> Result<(), ServiceError> {
        let slots = if R::cancelled_params(&notification).is_some() {
            &self.control_slots
        } else {
            &self.send_slots
        };
        let send_permit = self.reserve(slots).await?;
        let (responder, receiver) = tokio::sync::oneshot::channel();
        self.tx
            .send(PeerSinkMessage::Notification {
                notification,
                responder,
                send_permit,
            })
            .await
            .map_err(|_| ServiceError::TransportClosed)?;
        receiver.await.map_err(|_| ServiceError::TransportClosed)?
    }
    pub async fn send_request(&self, request: R::Req) -> Result<R::PeerResp, ServiceError> {
        self.send_request_with_option(request, PeerRequestOptions::no_options())
            .await?
            .await_response()
            .await
    }

    pub async fn send_cancellable_request(
        &self,
        request: R::Req,
        options: PeerRequestOptions,
    ) -> Result<RequestHandle<R>, ServiceError> {
        self.send_request_with_option(request, options).await
    }

    pub async fn send_request_with_option(
        &self,
        request: R::Req,
        options: PeerRequestOptions,
    ) -> Result<RequestHandle<R>, ServiceError> {
        self.send_request_with_option_and_subscription(request, options, None)
            .await
    }

    async fn send_request_with_option_and_subscription(
        &self,
        mut request: R::Req,
        options: PeerRequestOptions,
        subscription_sender: Option<SubscriptionChannel<R::PeerNot>>,
    ) -> Result<RequestHandle<R>, ServiceError> {
        let submitted_at = tokio::time::Instant::now();
        R::enforce_outbound_request(self)?;
        let admission = async {
            let response_permit = self.reserve(&self.response_slots).await?;
            let send_permit = self.reserve(&self.send_slots).await?;
            let queue_slot = self
                .tx
                .reserve()
                .await
                .map_err(|_| ServiceError::TransportClosed)?;
            Ok::<_, ServiceError>((response_permit, send_permit, queue_slot))
        };
        let admission_timeout = options
            .timeout
            .into_iter()
            .chain(options.max_total_timeout)
            .min();
        let (response_permit, send_permit, queue_slot) = match admission_timeout {
            Some(timeout) => {
                tokio::time::timeout(timeout.saturating_sub(submitted_at.elapsed()), admission)
                    .await
                    .map_err(|_| ServiceError::Timeout { timeout })??
            }
            None => admission.await?,
        };
        if let Some(timeout) = admission_timeout
            && submitted_at.elapsed() >= timeout
        {
            return Err(ServiceError::Timeout { timeout });
        }
        if let Ok(originating) = ORIGINATING_REQUEST.try_with(|id| id.clone()) {
            request
                .extensions_mut()
                .insert(OriginatingRequestId(originating));
        }
        let id = self.request_id_provider.next_request_id();
        let progress_token = self.progress_token_provider.next_progress_token();
        if let Some(metadata) = self.client_request_metadata.get() {
            let meta = request.get_meta_mut();
            meta.set_protocol_version(metadata.protocol_version.clone());
            meta.set_client_info(metadata.client_info.clone());
            meta.set_client_capabilities(metadata.client_capabilities.clone());
        }
        if let Some(meta) = options.meta.clone() {
            request.get_meta_mut().extend(meta);
        }
        request
            .get_meta_mut()
            .set_progress_token(progress_token.clone());
        let (responder, receiver) = tokio::sync::oneshot::channel();
        let watch_progress = options.reset_timeout_on_progress && options.timeout.is_some();
        let abandoned = CancellationToken::new();
        let registrations = RequestRegistrations {
            peer: self.clone(),
            id: id.clone(),
            progress_token: watch_progress.then(|| progress_token.clone()),
            abandoned: abandoned.clone(),
        };
        let progress_reset_rx = if watch_progress {
            let (sender, receiver) = mpsc::channel(1);
            self.progress_timeout_watchers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(progress_token.clone(), sender);
            Some(receiver)
        } else {
            None
        };
        if let Some(channel) = subscription_sender {
            self.subscription_channels_write()
                .insert(id.clone(), channel);
        }
        queue_slot.send(PeerSinkMessage::Request {
            request,
            id: id.clone(),
            responder,
            abandoned,
            response_permit,
            send_permit,
        });
        Ok(RequestHandle {
            id,
            rx: receiver,
            progress_token,
            options,
            peer: self.clone(),
            progress_reset_rx,
            submitted_at,
            _registrations: registrations,
        })
    }

    #[cfg(feature = "client")]
    pub(crate) async fn send_subscription_request(
        &self,
        request: R::Req,
        options: PeerRequestOptions,
        channel_capacity: usize,
    ) -> Result<(RequestHandle<R>, mpsc::Receiver<R::PeerNot>), ServiceError> {
        let (sender, receiver) = mpsc::channel(channel_capacity);
        let handle = self
            .send_request_with_option_and_subscription(
                request,
                options,
                Some((sender, channel_capacity)),
            )
            .await?;
        Ok((handle, receiver))
    }

    fn subscription_sender(&self, id: &RequestId) -> Option<SubscriptionChannel<R::PeerNot>> {
        self.subscription_channels_read().get(id).cloned()
    }

    pub(crate) fn unregister_subscription(&self, id: &RequestId) {
        self.subscription_channels_write().remove(id);
    }

    fn subscription_channels_read(
        &self,
    ) -> std::sync::RwLockReadGuard<'_, SubscriptionChannelMap<R::PeerNot>> {
        match self.subscription_channels.read() {
            Ok(channels) => channels,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn subscription_channels_write(
        &self,
    ) -> std::sync::RwLockWriteGuard<'_, SubscriptionChannelMap<R::PeerNot>> {
        match self.subscription_channels.write() {
            Ok(channels) => channels,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Snapshot the enqueue outcomes shared by all clones of this peer.
    pub fn cancellation_enqueue_counts(&self) -> CancellationEnqueueCounts {
        use std::sync::atomic::Ordering::Relaxed;

        let counters = &self.cancellation_enqueue_counts;
        CancellationEnqueueCounts {
            queued: counters.queued.load(Relaxed),
            control_capacity: counters.control_capacity.load(Relaxed),
            queue_full: counters.queue_full.load(Relaxed),
            transport_closed: counters.transport_closed.load(Relaxed),
        }
    }

    pub(crate) fn try_cancel_request(&self, id: RequestId, reason: Option<String>) {
        use std::sync::atomic::Ordering::Relaxed;

        let counters = &self.cancellation_enqueue_counts;
        let Ok(send_permit) = self.control_slots.clone().try_acquire_owned() else {
            counters.control_capacity.fetch_add(1, Relaxed);
            tracing::warn!(%id, disposition = "control_capacity", "MCP cancellation not queued");
            return;
        };
        let notification = CancelledNotification {
            params: CancelledNotificationParam {
                request_id: Some(id.clone()),
                reason,
                meta: None,
            },
            method: crate::model::CancelledNotificationMethod,
            extensions: Default::default(),
        };
        let (responder, _receiver) = tokio::sync::oneshot::channel();
        match self.tx.try_send(PeerSinkMessage::Notification {
            notification: notification.into(),
            responder,
            send_permit,
        }) {
            Ok(()) => {
                counters.queued.fetch_add(1, Relaxed);
                tracing::debug!(%id, disposition = "queued", "MCP cancellation queued; remote outcome unknown");
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                counters.queue_full.fetch_add(1, Relaxed);
                tracing::warn!(%id, disposition = "queue_full", "MCP cancellation not queued");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                counters.transport_closed.fetch_add(1, Relaxed);
                tracing::warn!(%id, disposition = "transport_closed", "MCP cancellation not queued");
            }
        }
    }

    fn notify_progress_timeout_watcher(&self, progress_token: &ProgressToken) {
        let watchers = self
            .progress_timeout_watchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = watchers.get(progress_token) {
            // Coalesce progress while the caller already has a reset queued.
            let _ = sender.try_send(());
        }
    }

    /// Snapshot of the peer's handshake info.
    pub fn peer_info(&self) -> Option<Arc<R::PeerInfo>> {
        self.info.read().expect("peer info lock poisoned").clone()
    }

    /// Stores the peer's handshake info, overwriting any previous value.
    pub fn set_peer_info(&self, info: R::PeerInfo) {
        *self.info.write().expect("peer info lock poisoned") = Some(Arc::new(info));
    }

    #[cfg(feature = "client")]
    pub(crate) fn set_client_request_metadata(&self, metadata: ClientRequestMetadata) {
        let result = self.client_request_metadata.set(metadata);
        debug_assert!(result.is_ok(), "client request metadata set more than once");
    }

    /// Marks an inline lifecycle session that opened on `protocol_version`.
    #[cfg(feature = "server")]
    pub(crate) fn set_inline_protocol_version(&self, protocol_version: ProtocolVersion) {
        let result = self.inline_protocol_version.set(protocol_version);
        debug_assert!(result.is_ok(), "inline protocol version set more than once");
    }

    /// The version an inline lifecycle session opened on. Such a session never
    /// stores peer info.
    #[cfg(feature = "server")]
    pub(crate) fn inline_protocol_version(&self) -> Option<&ProtocolVersion> {
        self.inline_protocol_version.get()
    }

    #[cfg(feature = "server")]
    pub(crate) fn request_metadata_required(&self) -> bool {
        self.inline_protocol_version.get().is_some()
    }

    pub fn is_transport_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

#[derive(Debug)]
pub struct RunningService<R: ServiceRole, S: Service<R>> {
    service: Arc<S>,
    peer: Peer<R>,
    handle: Option<tokio::task::JoinHandle<QuitReason>>,
    cancellation_token: CancellationToken,
    #[cfg(feature = "client")]
    serve_loop_ct: CancellationToken,
    dg: DropGuard,
}
impl<R: ServiceRole, S: Service<R>> Deref for RunningService<R, S> {
    type Target = Peer<R>;

    fn deref(&self) -> &Self::Target {
        &self.peer
    }
}

impl<R: ServiceRole, S: Service<R>> RunningService<R, S> {
    #[inline]
    pub fn peer(&self) -> &Peer<R> {
        &self.peer
    }
    #[inline]
    pub fn service(&self) -> &S {
        self.service.as_ref()
    }
    #[inline]
    pub fn cancellation_token(&self) -> RunningServiceCancellationToken {
        RunningServiceCancellationToken(self.cancellation_token.clone())
    }

    /// Returns true if the service has been closed or cancelled.
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.handle
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished)
            || self.cancellation_token.is_cancelled()
    }

    /// Wait for the service to complete.
    ///
    /// This will block until the service loop terminates (either due to
    /// cancellation, transport closure, or an error).
    #[inline]
    pub async fn waiting(mut self) -> Result<QuitReason, tokio::task::JoinError> {
        match self.handle.take() {
            Some(handle) => handle.await,
            None => Ok(QuitReason::Closed),
        }
    }

    /// Gracefully close the connection and wait for cleanup to complete.
    ///
    /// This method cancels the service, waits for the background task to finish
    /// (which includes calling `transport.close()`), and ensures all cleanup
    /// operations complete before returning.
    ///
    /// Unlike [`cancel`](Self::cancel), this method takes `&mut self` and can be
    /// called without consuming the `RunningService`. After calling this method,
    /// the service is considered closed and subsequent operations will fail.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let mut client = ().serve(transport).await?;
    /// // ... use the client ...
    /// client.close().await?;
    /// ```
    pub async fn close(&mut self) -> Result<QuitReason, tokio::task::JoinError> {
        let Some(handle) = self.handle.as_mut() else {
            return Ok(QuitReason::Closed);
        };
        self.cancellation_token.cancel();
        let result = handle.await;
        self.handle.take();
        result
    }

    /// Gracefully close the connection with a timeout.
    ///
    /// Similar to [`close`](Self::close), but returns after the specified timeout
    /// if the cleanup doesn't complete in time. This is useful for ensuring
    /// a bounded shutdown time.
    ///
    /// Returns `Ok(Some(reason))` if shutdown completed within the timeout,
    /// `Ok(None)` if the timeout was reached, or `Err` if there was a join error.
    pub async fn close_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<QuitReason>, tokio::task::JoinError> {
        if let Some(handle) = self.handle.as_mut() {
            self.cancellation_token.cancel();
            match tokio::time::timeout(timeout, handle).await {
                Ok(result) => {
                    self.handle.take();
                    result.map(Some)
                }
                Err(_elapsed) => {
                    tracing::warn!(
                        "close_with_timeout: cleanup did not complete within {:?}",
                        timeout
                    );
                    Ok(None)
                }
            }
        } else {
            Ok(Some(QuitReason::Closed))
        }
    }

    /// Cancel the service and wait for cleanup to complete.
    ///
    /// This consumes the `RunningService` and ensures the connection is properly
    /// closed. For a non-consuming alternative, see [`close`](Self::close).
    pub async fn cancel(mut self) -> Result<QuitReason, tokio::task::JoinError> {
        // Disarm the drop guard since we're handling cancellation explicitly
        let _ = std::mem::replace(&mut self.dg, self.cancellation_token.clone().drop_guard());
        self.close().await
    }
}

impl<R: ServiceRole, S: Service<R>> Drop for RunningService<R, S> {
    fn drop(&mut self) {
        if self.handle.is_some() && !self.cancellation_token.is_cancelled() {
            tracing::debug!(
                "RunningService dropped without explicit close(). \
                 The connection will be closed asynchronously. \
                 For guaranteed cleanup, call close() or cancel() before dropping."
            );
        }
        // The DropGuard will handle cancellation
    }
}

// use a wrapper type so we can tweak the implementation if needed
pub struct RunningServiceCancellationToken(CancellationToken);

impl RunningServiceCancellationToken {
    pub fn cancel(self) {
        self.0.cancel();
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum QuitReason {
    Cancelled,
    Closed,
    JoinError(tokio::task::JoinError),
    /// A response write or transport close failed.
    TransportError(DynamicTransportError),
    /// The peer exceeded a hard service resource limit while writes were stalled.
    Overloaded,
}

/// Request execution context
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RequestContext<R: ServiceRole> {
    /// this token will be cancelled when the [`CancelledNotification`] is received.
    pub ct: CancellationToken,
    pub id: RequestId,
    pub meta: RequestMetaObject,
    pub extensions: Extensions,
    /// An interface to fetch the remote client or server
    pub peer: Peer<R>,
}

impl<R: ServiceRole> RequestContext<R> {
    /// Create a new RequestContext.
    pub fn new(id: RequestId, peer: Peer<R>) -> Self {
        Self {
            ct: CancellationToken::new(),
            id,
            meta: RequestMetaObject::default(),
            extensions: Extensions::default(),
            peer,
        }
    }
}

#[cfg(feature = "server")]
impl RequestContext<RoleServer> {
    /// The current request's protocol version, falling back to legacy handshake state.
    pub fn protocol_version(&self) -> Option<crate::model::ProtocolVersion> {
        self.meta.protocol_version().or_else(|| {
            self.peer
                .peer_info()
                .map(|info| info.protocol_version.clone())
        })
    }

    /// The current request's client implementation, falling back only for legacy sessions.
    pub fn client_info(&self) -> Option<Implementation> {
        if self.peer.request_metadata_required() {
            self.meta.client_info()
        } else {
            self.meta
                .client_info()
                .or_else(|| self.peer.peer_info().map(|info| info.client_info.clone()))
        }
    }

    /// The current request's client capabilities, falling back only for legacy sessions.
    pub fn client_capabilities(&self) -> Option<ClientCapabilities> {
        if self.peer.request_metadata_required() {
            self.meta.client_capabilities()
        } else {
            self.meta
                .client_capabilities()
                .or_else(|| self.peer.peer_info().map(|info| info.capabilities.clone()))
        }
    }
}

/// Request execution context
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NotificationContext<R: ServiceRole> {
    pub meta: NotificationMetaObject,
    pub extensions: Extensions,
    /// An interface to fetch the remote client or server
    pub peer: Peer<R>,
}

/// Use this function to skip initialization process
pub fn serve_directly<R, S, T, E, A>(
    service: S,
    transport: T,
    peer_info: Option<R::PeerInfo>,
) -> RunningService<R, S>
where
    R: ServiceRole,
    R::PeerNot: ProgressNotificationToken,
    S: Service<R>,
    T: IntoTransport<R, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    serve_directly_with_ct(service, transport, peer_info, Default::default())
}

/// Use this function to skip initialization process
pub fn serve_directly_with_ct<R, S, T, E, A>(
    service: S,
    transport: T,
    peer_info: Option<R::PeerInfo>,
    ct: CancellationToken,
) -> RunningService<R, S>
where
    R: ServiceRole,
    R::PeerNot: ProgressNotificationToken,
    S: Service<R>,
    T: IntoTransport<R, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let (peer, peer_rx) = Peer::new(Arc::new(AtomicU32RequestIdProvider::default()), peer_info);
    R::configure_direct_peer(&peer, &service.get_info());
    serve_inner(
        service,
        transport.into_transport(),
        peer,
        peer_rx,
        VecDeque::new(),
        ct,
    )
}

/// Spawn a task that may hold `!Send` state when the `local` feature is active.
///
/// Without the `local` feature this is `tokio::spawn` (requires `Future: Send + 'static`).
/// With `local` it uses `tokio::task::spawn_local` (requires only `Future: 'static`).
#[cfg(not(feature = "local"))]
fn spawn_service_task<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(future)
}

#[cfg(feature = "local")]
fn spawn_service_task<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    tokio::task::spawn_local(future)
}

/// Run the service loop over `transport`.
///
/// `initial_messages` are messages the caller already read from `transport`
/// (e.g. the first request of an `initialize`-less session). They are
/// dispatched by the loop, in order, before anything else is read from the
/// transport, so that their handlers run with the loop draining `peer_rx`.
#[instrument(skip_all)]
fn serve_inner<R, S, T>(
    service: S,
    transport: T,
    peer: Peer<R>,
    mut peer_rx: tokio::sync::mpsc::Receiver<PeerSinkMessage<R>>,
    initial_messages: VecDeque<RxJsonRpcMessage<R>>,
    ct: CancellationToken,
) -> RunningService<R, S>
where
    R: ServiceRole,
    R::PeerNot: ProgressNotificationToken,
    S: Service<R>,
    T: Transport<R> + 'static,
{
    const MAX_RESPONSE_SENDS: usize = 64;
    let peer_info = peer.peer_info();
    if R::IS_CLIENT {
        tracing::info!(?peer_info, "Service initialized as client");
    } else {
        tracing::info!(?peer_info, "Service initialized as server");
    }

    let mut local_ct_pool = HashMap::<RequestId, Arc<CancellationToken>>::new();
    let shared_service = Arc::new(service);
    // for return
    let service = shared_service.clone();

    // let message_sink = tokio::sync::
    // let mut stream = std::pin::pin!(stream);
    let serve_loop_ct = ct.child_token();
    #[cfg(feature = "client")]
    let running_service_ct = serve_loop_ct.clone();
    let peer_return: Peer<R> = peer.clone();
    let current_span = tracing::Span::current();
    let handle = spawn_service_task(async move {
        let _cancel_on_exit = serve_loop_ct.clone().drop_guard();
        let mut transport = transport.into_transport();
        let mut batch_messages = initial_messages;
        let mut send_task_set = tokio::task::JoinSet::<SendTaskResult>::new();
        struct ClearPending<R: ServiceRole>(Peer<R>);
        impl<R: ServiceRole> Drop for ClearPending<R> {
            fn drop(&mut self) {
                self.0.pending_responses().clear();
            }
        }
        let _clear_pending = ClearPending(peer.clone());
        let mut response_send_tasks = tokio::task::JoinSet::<Result<(), DynamicTransportError>>::new();
        type HandlerResponse<R> = (Arc<CancellationToken>, RequestId, TxJsonRpcMessage<R>);
        let mut handler_tasks = tokio::task::JoinSet::<Option<HandlerResponse<R>>>::new();
        #[derive(Debug)]
        enum SendTaskResult {
            Request {
                id: RequestId,
                result: Result<(), DynamicTransportError>,
                _permit: OwnedSemaphorePermit,
            },
            Notification {
                responder: Responder<Result<(), ServiceError>>,
                cancellation_param: Option<CancelledNotificationParam>,
                result: Result<(), DynamicTransportError>,
                _permit: OwnedSemaphorePermit,
            },
        }
        #[derive(Debug)]
        enum Event<R: ServiceRole> {
            ProxyMessage(PeerSinkMessage<R>),
            PeerMessage(RxJsonRpcMessage<R>),
            HandlerResult(Result<Option<HandlerResponse<R>>, tokio::task::JoinError>),
            SendTaskResult(SendTaskResult),
            ResponseSendTaskResult(Result<Result<(), DynamicTransportError>, tokio::task::JoinError>),
            Quit(QuitReason, Duration),
        }

        let mut draining: Option<(QuitReason, tokio::time::Instant)> = None;
        let quit_reason = loop {
            if draining.is_some()
                && handler_tasks.is_empty()
                && send_task_set.is_empty()
                && response_send_tasks.is_empty()
            {
                break draining.take().expect("draining").0;
            }
            let evt = if let Some(m) = batch_messages.pop_front() {
                Event::PeerMessage(m)
            } else {
                tokio::select! {
                    result = handler_tasks.join_next(),
                        if !handler_tasks.is_empty() && response_send_tasks.len() < MAX_RESPONSE_SENDS =>
                    {
                        Event::HandlerResult(result.expect("non-empty handler task set"))
                    }
                    m = transport.receive(), if draining.is_none() => {
                        if let Some(m) = m {
                            Event::PeerMessage(m)
                        } else {
                            // input stream closed
                            tracing::info!("input stream terminated");
                            Event::Quit(QuitReason::Closed, Duration::from_secs(5))
                        }
                    }
                    m = peer_rx.recv(), if !peer_rx.is_closed() => {
                        if let Some(m) = m {
                            Event::ProxyMessage(m)
                        } else {
                            continue
                        }
                    }
                    m = send_task_set.join_next(), if !send_task_set.is_empty() => {
                        let Some(result) = m else {
                            continue
                        };
                        match result {
                            Err(e) => {
                                // join error, which is serious, we should quit.
                                tracing::error!(%e, "send request task encounter a tokio join error");
                                if draining.is_some() {
                                    continue;
                                }
                                break QuitReason::JoinError(e)
                            }
                            Ok(result) => {
                                Event::SendTaskResult(result)
                            }
                        }
                    }
                    result = response_send_tasks.join_next(), if !response_send_tasks.is_empty() => {
                        Event::ResponseSendTaskResult(
                            result.expect("non-empty response send task set")
                        )
                    }
                    _ = serve_loop_ct.cancelled(), if draining.is_none() => {
                        tracing::info!("task cancelled");
                        Event::Quit(QuitReason::Cancelled, Duration::from_secs(2))
                    }
                    _ = async {
                        let (_, deadline) = draining.as_ref().expect("draining");
                        tokio::time::sleep_until(*deadline).await;
                    }, if draining.is_some() => {
                        tracing::warn!("timed out draining in-flight responses");
                        break draining.take().expect("draining").0;
                    }
                }
            };

            tracing::trace!(?evt, "new event");
            match evt {
                Event::Quit(reason, timeout) => {
                    draining = Some((reason, tokio::time::Instant::now() + timeout));
                    // No further input will be read, so peer requests cannot finish.
                    // Notifications and response sends still run through this loop.
                    peer.pending_responses().clear();
                }
                Event::SendTaskResult(SendTaskResult::Request { id, result, .. }) => {
                    if let Err(e) = result
                        && let Some(responder) = peer.pending_responses().remove(&id) {
                            let _ = responder.responder.send(Err(ServiceError::TransportSend(e)));
                        }
                }
                Event::SendTaskResult(SendTaskResult::Notification {
                    responder,
                    result,
                    cancellation_param,
                    ..
                }) => {
                    let response = if let Err(e) = result {
                        Err(ServiceError::TransportSend(e))
                    } else {
                        Ok(())
                    };
                    let _ = responder.send(response);
                    if let Some(param) = cancellation_param
                        && let Some(request_id) = &param.request_id
                            && let Some(responder) = peer.pending_responses().remove(request_id) {
                                tracing::info!(id = %request_id, reason = param.reason, "cancelled");
                                let _response_result = responder.responder.send(Err(ServiceError::Cancelled {
                                    reason: param.reason.clone(),
                                }));
                            }
                }
                Event::ResponseSendTaskResult(Ok(Ok(()))) => {}
                Event::ResponseSendTaskResult(Ok(Err(error))) => break QuitReason::TransportError(error),
                Event::ResponseSendTaskResult(Err(error)) => break QuitReason::JoinError(error),
                Event::HandlerResult(Ok(Some((token, id, message)))) => {
                    // An id can be cancelled and reused before its old handler exits.
                    if local_ct_pool.get(&id).is_some_and(|current| Arc::ptr_eq(current, &token)) {
                        local_ct_pool.remove(&id);
                        token.cancel();
                        response_send_tasks.spawn(
                            transport.send(message)
                                .map(|result| result.map_err(DynamicTransportError::new::<T, R>))
                                .in_current_span(),
                        );
                    }
                }
                Event::HandlerResult(Ok(None)) => {}
                Event::HandlerResult(Err(error)) => break QuitReason::JoinError(error),
                Event::ProxyMessage(PeerSinkMessage::Request {
                    request, id, responder, abandoned, response_permit, send_permit,
                }) => {
                    if draining.is_some() {
                        let _ = responder.send(Err(ServiceError::TransportClosed));
                        continue;
                    }
                    {
                        let mut pending = peer.pending_responses();
                        if abandoned.is_cancelled() || responder.is_closed() {
                            continue;
                        }
                        pending.insert(id.clone(), PendingResponse {
                            responder,
                            is_subscription: R::is_subscription_request(&request),
                            _response_permit: response_permit,
                        });
                    }
                    let send = transport.send(JsonRpcMessage::request(request, id.clone()));
                    send_task_set.spawn(async move {
                        SendTaskResult::Request {
                            id,
                            result: send.await.map_err(DynamicTransportError::new::<T, R>),
                            _permit: send_permit,
                        }
                    }.in_current_span());
                }
                Event::ProxyMessage(PeerSinkMessage::Notification { notification, responder, send_permit }) => {
                    let cancellation_param = R::cancelled_params(&notification).cloned();
                    let send = transport.send(JsonRpcMessage::notification(notification));
                    send_task_set.spawn(async move {
                        SendTaskResult::Notification {
                            responder,
                            cancellation_param,
                            result: send.await.map_err(DynamicTransportError::new::<T, R>),
                            _permit: send_permit,
                        }
                    }.in_current_span());
                }
                Event::PeerMessage(JsonRpcMessage::Request(JsonRpcRequest {
                    id,
                    mut request,
                    ..
                })) => {
                    tracing::debug!(%id, ?request, "received request");
                    let association = peer_request_association(&request, &peer.pending_responses());
                    let handler_permit = peer.handler_slots.clone().try_acquire_owned().ok();
                    let rejection = if handler_tasks.len() >= Peer::<R>::MAX_HANDLERS || handler_permit.is_none() {
                        Some(McpError::internal_error("Too many active MCP handlers", None))
                    } else {
                        R::enforce_peer_request_association(
                            &request, peer.peer_info().as_deref(), association,
                        ).err()
                    };
                    if let Some(error) = rejection {
                        tracing::warn!(%id, message = %error.message, "rejected peer request");
                        if response_send_tasks.len() >= MAX_RESPONSE_SENDS {
                            break QuitReason::Overloaded;
                        }
                        response_send_tasks.spawn(
                            transport.send(JsonRpcMessage::error(error, Some(id)))
                                .map(|result| result.map_err(DynamicTransportError::new::<T, R>))
                                .in_current_span(),
                        );
                        continue;
                    }
                    {
                        let service = shared_service.clone();
                        let request_ct = Arc::new(serve_loop_ct.child_token());
                        let context_ct = request_ct.child_token();
                        if let Some(previous) = local_ct_pool.insert(id.clone(), request_ct.clone()) {
                            previous.cancel();
                        }
                        let mut extensions = Extensions::new();
                        let mut meta = RequestMetaObject::new();
                        // avoid clone
                        // swap meta firstly, otherwise progress token will be lost
                        std::mem::swap(&mut meta, request.get_meta_mut());
                        std::mem::swap(&mut extensions, request.extensions_mut());
                        let context = RequestContext {
                            ct: context_ct,
                            id: id.clone(),
                            peer: peer.clone(),
                            meta,
                            extensions,
                        };
                        let current_span = tracing::Span::current();
                        let handler_id = id.clone();
                        let handler_version = context.meta.protocol_version();
                        let task = async move {
                            let _handler_permit = handler_permit;
                            let handled = std::panic::AssertUnwindSafe(async move {
                                ORIGINATING_REQUEST.scope(
                                    handler_id,
                                    ORIGINATING_PROTOCOL_VERSION.scope(
                                        handler_version,
                                        service.handle_request(request, context),
                                    ),
                                ).await
                            }).catch_unwind().await;
                            let result = handled.unwrap_or_else(|_| {
                                tracing::error!(%id, "request handler panicked");
                                Err(McpError::internal_error("MCP request handler panicked", None))
                            });
                            let response = match result {
                                Ok(result) => JsonRpcMessage::response(result, id.clone()),
                                Err(error) => JsonRpcMessage::error(error, Some(id.clone())),
                            };
                            Some((request_ct, id, response))
                        }.instrument(current_span);
                        #[cfg(not(feature = "local"))]
                        handler_tasks.spawn(task);
                        #[cfg(feature = "local")]
                        handler_tasks.spawn_local(task);
                    }
                }
                Event::PeerMessage(JsonRpcMessage::Notification(JsonRpcNotification {
                    notification,
                    ..
                })) => {
                    tracing::trace!(?notification, "received notification");
                    R::invalidate_response_cache(&peer, &notification).await;
                    let subscription_id =
                        if let Some(cancelled) = R::peer_cancelled_params(&notification) {
                            let request_id = cancelled.request_id.clone();
                            // Modern servers cancel listen requests; legacy peers cancel
                            // requests they originated, even when both directions share an ID.
                            if R::peer_cancels_subscriptions(&peer) {
                                if let Some(request_id) = request_id.as_ref() {
                                    let mut pending = peer.pending_responses();
                                    if pending.get(request_id).is_some_and(|entry| entry.is_subscription)
                                        && let Some(pending) = pending.remove(request_id)
                                    {
                                        let _ = pending.responder.send(Err(ServiceError::Cancelled {
                                            reason: cancelled.reason.clone(),
                                        }));
                                    } else {
                                        tracing::debug!(%request_id, "ignoring cancellation of unknown subscription");
                                        continue;
                                    }
                                }
                                request_id
                            } else {
                                if let Some(request_id) = request_id.as_ref()
                                    && let Some(ct) = local_ct_pool.remove(request_id)
                                {
                                    tracing::info!(id = %request_id, reason = cancelled.reason, "cancelled");
                                    ct.cancel();
                                }
                                None
                            }
                        } else {
                            notification.get_meta().subscription_id()
                        };
                    if let Some(subscription_id) = subscription_id
                        && let Some((sender, capacity)) =
                            peer.subscription_sender(&subscription_id)
                    {
                        match sender.try_send(notification) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                tracing::warn!(
                                    id = %subscription_id,
                                    capacity,
                                    "subscription notification buffer full"
                                );
                                if R::IS_CLIENT
                                    && let Some(responder) =
                                        peer.pending_responses().remove(&subscription_id)
                                {
                                    let _ = responder.responder
                                        .send(Err(ServiceError::SubscriptionLagged { capacity }));
                                }
                                peer.unregister_subscription(&subscription_id);
                                peer.try_cancel_request(
                                    subscription_id,
                                    Some("subscription notification buffer full".to_owned()),
                                );
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                peer.unregister_subscription(&subscription_id);
                                peer.try_cancel_request(
                                    subscription_id,
                                    Some("subscription notification receiver closed".to_owned()),
                                );
                            }
                        }
                        continue;
                    }
                    let mut notification = notification;
                    if let Some(progress_token) = notification.progress_token() {
                        peer.notify_progress_timeout_watcher(progress_token);
                    }
                    let handler_permit = peer.handler_slots.clone().try_acquire_owned().ok();
                    if handler_tasks.len() >= Peer::<R>::MAX_HANDLERS || handler_permit.is_none() {
                        // The internal control state above still progresses.
                        if notification.progress_token().is_some() || R::peer_cancelled_params(&notification).is_some() {
                            tracing::debug!("skipping control callback at MCP handler capacity");
                            continue;
                        }
                        break QuitReason::Overloaded;
                    }
                    {
                        let service = shared_service.clone();
                        let mut extensions = Extensions::new();
                        let mut meta = NotificationMetaObject::new();
                        // avoid clone
                        std::mem::swap(&mut extensions, notification.extensions_mut());
                        std::mem::swap(&mut meta, notification.get_meta_mut());
                        let context = NotificationContext {
                            peer: peer.clone(),
                            meta,
                            extensions,
                        };
                        let current_span = tracing::Span::current();
                        let task = async move {
                            let _handler_permit = handler_permit;
                            match std::panic::AssertUnwindSafe(async move {
                                service.handle_notification(notification, context).await
                            }).catch_unwind().await {
                                Ok(Ok(())) => {}
                                Ok(Err(error)) => tracing::warn!(%error, "Error handling notification"),
                                Err(_) => tracing::error!("notification handler panicked"),
                            }
                            None
                        }.instrument(current_span);
                        #[cfg(not(feature = "local"))]
                        handler_tasks.spawn(task);
                        #[cfg(feature = "local")]
                        handler_tasks.spawn_local(task);
                    }
                }
                Event::PeerMessage(JsonRpcMessage::Response(JsonRpcResponse {
                    result,
                    id,
                    ..
                })) => {
                    if let Some(responder) =
                        remove_pending_request(&mut peer.pending_responses(), &id)
                    {
                        let response_result = responder.responder.send(Ok(result));
                        if let Err(_error) = response_result {
                            tracing::warn!(%id, "Error sending response");
                        }
                    }
                }
                Event::PeerMessage(JsonRpcMessage::Error(JsonRpcError { error, id, .. })) => {
                    let Some(id) = id else {
                        // MCP error responses without an id (e.g. Parse error / Invalid Request)
                        // can't be routed back to a pending request — log and drop.
                        tracing::debug!(?error, "received id-less peer error");
                        continue;
                    };
                    if let Some(responder) =
                        remove_pending_request(&mut peer.pending_responses(), &id)
                    {
                        let service_error = if error.is_transport_closed() {
                            ServiceError::TransportClosed
                        } else {
                            ServiceError::McpError(error)
                        };
                        let _response_result = responder.responder.send(Err(service_error));
                        if let Err(_error) = _response_result {
                            tracing::warn!(%id, "Error sending response");
                        }
                    }
                }
            }
        };

        // After the bounded response drain, cancel any handlers still running.
        // EOF does not cancel the externally supplied service token.
        serve_loop_ct.cancel();
        drop(peer_rx);
        peer.pending_responses().clear();
        handler_tasks.shutdown().await;
        // A pending send may hold the transport's writer lock. Abort and join
        // those tasks before closing, especially when the drain timed out.
        send_task_set.shutdown().await;
        response_send_tasks.shutdown().await;

        let quit_reason = match transport.close().await {
            Err(error) => {
                tracing::error!(%error, "fail to close sink");
                match quit_reason {
                    QuitReason::Closed | QuitReason::Cancelled => {
                        QuitReason::TransportError(DynamicTransportError::new::<T, R>(error))
                    }
                    reason => reason,
                }
            }
            Ok(()) => quit_reason,
        };
        tracing::info!(?quit_reason, "serve finished");
        quit_reason
    }.instrument(current_span));
    RunningService {
        service,
        peer: peer_return,
        handle: Some(handle),
        cancellation_token: ct.clone(),
        #[cfg(feature = "client")]
        serve_loop_ct: running_service_ct,
        dg: ct.drop_guard(),
    }
}

#[cfg(all(test, feature = "server", not(feature = "local")))]
mod lifecycle_tests {
    use super::*;
    use crate::model::{
        ClientNotification, ClientRequest, PingRequest, ServerConfig, ServerRequest, ServerResult,
    };
    use std::{io, sync::Arc, time::Duration};
    use tokio::sync::{Notify, mpsc};

    type ServerTx = TxJsonRpcMessage<RoleServer>;
    type ServerRx = RxJsonRpcMessage<RoleServer>;

    #[derive(Default)]
    struct ProbeService {
        handler_started: Arc<Notify>,
        handler_released: CancellationToken,
    }
    impl Service<RoleServer> for ProbeService {
        async fn handle_request(
            &self,
            _request: ClientRequest,
            context: RequestContext<RoleServer>,
        ) -> Result<ServerResult, McpError> {
            match context.id {
                RequestId::Number(7) => panic!("fixture handler panic"),
                RequestId::Number(8) => {
                    let _release = self.handler_released.clone().drop_guard();
                    self.handler_started.notify_one();
                    std::future::pending().await
                }
                _ => Ok(ServerResult::empty(())),
            }
        }

        async fn handle_notification(
            &self,
            _notification: ClientNotification,
            _context: NotificationContext<RoleServer>,
        ) -> Result<(), McpError> {
            Ok(())
        }

        fn get_info(&self) -> ServerConfig {
            ServerConfig::default()
        }
    }

    #[derive(Clone, Copy)]
    enum SendMode {
        Delivered,
        Stall,
        FailResponse,
    }

    struct ProbeTransport {
        input: mpsc::Receiver<ServerRx>,
        sends: mpsc::UnboundedSender<ServerTx>,
        mode: SendMode,
        close_started: CancellationToken,
        allow_close: Option<CancellationToken>,
    }
    impl Transport<RoleServer> for ProbeTransport {
        type Error = io::Error;

        fn send(
            &mut self,
            message: ServerTx,
        ) -> impl Future<Output = io::Result<()>> + Send + 'static {
            let mode = self.mode;
            let sends = self.sends.clone();
            async move {
                let response = matches!(message, JsonRpcMessage::Response(_));
                sends.send(message).map_err(io::Error::other)?;
                match mode {
                    SendMode::Stall => std::future::pending().await,
                    SendMode::FailResponse if response => {
                        Err(io::Error::other("fixture write failed"))
                    }
                    _ => Ok(()),
                }
            }
        }

        async fn receive(&mut self) -> Option<ServerRx> {
            self.input.recv().await
        }

        async fn close(&mut self) -> io::Result<()> {
            self.close_started.cancel();
            if let Some(allow_close) = &self.allow_close {
                allow_close.cancelled().await;
            }
            Ok(())
        }
    }

    fn fixture(
        mode: SendMode,
    ) -> (
        ProbeTransport,
        mpsc::Sender<ServerRx>,
        mpsc::UnboundedReceiver<ServerTx>,
    ) {
        let (source, input) = mpsc::channel(2);
        let (sends, output) = mpsc::unbounded_channel();
        (
            ProbeTransport {
                input,
                sends,
                mode,
                close_started: CancellationToken::new(),
                allow_close: None,
            },
            source,
            output,
        )
    }

    fn send_ping() -> ServerRequest {
        ServerRequest::PingRequest(PingRequest {
            method: Default::default(),
            extensions: Default::default(),
        })
    }

    fn incoming_ping(id: i64) -> ServerRx {
        JsonRpcMessage::request(
            ClientRequest::PingRequest(PingRequest {
                method: Default::default(),
                extensions: Default::default(),
            }),
            RequestId::Number(id),
        )
    }

    #[tokio::test]
    async fn request_deadlines_do_not_wait_for_a_stalled_writer() {
        let (transport, _input, mut sends) = fixture(SendMode::Stall);
        let service = serve_directly(ProbeService::default(), transport, None);
        let limit = Duration::from_millis(10);
        for options in [
            PeerRequestOptions::with_timeout(limit),
            PeerRequestOptions::no_options().with_max_total_timeout(limit),
            PeerRequestOptions::with_timeout(limit).reset_timeout_on_progress(),
        ] {
            let handle = service
                .send_request_with_option(send_ping(), options)
                .await
                .unwrap();
            assert!(matches!(
                sends.recv().await.unwrap(),
                JsonRpcMessage::Request(_)
            ));
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(1), handle.await_response()).await.unwrap(),
                Err(ServiceError::Timeout { timeout }) if timeout == limit
            ));
            assert!(matches!(
                sends.recv().await.unwrap(),
                JsonRpcMessage::Notification(_)
            ));
            assert!(service.pending_responses().is_empty());
        }
    }

    #[tokio::test]
    async fn abandoning_admitted_request_removes_response_progress_and_subscription() {
        let (transport, _input, mut sends) = fixture(SendMode::Delivered);
        let service = serve_directly(ProbeService::default(), transport, None);
        let (sender, _notifications) = mpsc::channel(1);
        let options =
            PeerRequestOptions::with_timeout(Duration::from_secs(30)).reset_timeout_on_progress();
        let handle = service
            .send_request_with_option_and_subscription(send_ping(), options, Some((sender, 1)))
            .await
            .unwrap();
        let id = handle.id.clone();
        let token = handle.progress_token.clone();
        sends.recv().await.unwrap();
        assert!(service.pending_responses().contains_key(&id));
        assert!(service.subscription_sender(&id).is_some());
        assert!(
            service
                .progress_timeout_watchers
                .lock()
                .unwrap()
                .contains_key(&token)
        );
        let mut wait = Box::pin(handle.await_response());
        assert!(futures::poll!(wait.as_mut()).is_pending());
        drop(wait);
        assert!(service.pending_responses().is_empty());
        assert!(service.subscription_sender(&id).is_none());
        assert!(service.progress_timeout_watchers.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn eof_is_closed_without_cancelling_the_external_token() {
        let (transport, input, _sends) = fixture(SendMode::Delivered);
        let external = CancellationToken::new();
        let service =
            serve_directly_with_ct(ProbeService::default(), transport, None, external.clone());
        drop(input);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !service.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!external.is_cancelled());
        assert!(matches!(
            service.waiting().await.unwrap(),
            QuitReason::Closed
        ));
    }

    #[tokio::test]
    async fn close_retry_joins_after_timeout_and_interruption() {
        let (mut transport, _input, _sends) = fixture(SendMode::Delivered);
        let started = transport.close_started.clone();
        let allow = CancellationToken::new();
        transport.allow_close = Some(allow.clone());
        let mut service = serve_directly(ProbeService::default(), transport, None);
        assert!(
            service
                .close_with_timeout(Duration::from_millis(10))
                .await
                .unwrap()
                .is_none()
        );
        started.cancelled().await;
        let mut interrupted = Box::pin(service.close());
        assert!(futures::poll!(interrupted.as_mut()).is_pending());
        drop(interrupted);
        allow.cancel();
        assert!(matches!(
            service.close().await.unwrap(),
            QuitReason::Cancelled
        ));
    }

    #[tokio::test]
    async fn supervised_handler_panic_replies_and_close_releases_pending_handler() {
        let (transport, input, mut sends) = fixture(SendMode::Delivered);
        let handler = ProbeService::default();
        let started = handler.handler_started.clone();
        let released = handler.handler_released.clone();
        let mut service = serve_directly(handler, transport, None);
        input.send(incoming_ping(7)).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(1), sends.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(reply, JsonRpcMessage::Error(error) if error.id == Some(RequestId::Number(7)))
        );
        input.send(incoming_ping(8)).await.unwrap();
        started.notified().await;
        assert!(matches!(
            service.close().await.unwrap(),
            QuitReason::Cancelled
        ));
        assert!(released.is_cancelled());
    }

    #[tokio::test]
    async fn ordinary_send_backpressure_preserves_cancellation_reserve() {
        let (transport, _input, mut sends) = fixture(SendMode::Stall);
        let service = serve_directly(ProbeService::default(), transport, None);
        let mut handles = Vec::new();
        for _ in 0..Peer::<RoleServer>::MAX_OUTBOUND_SENDS {
            handles.push(
                service
                    .send_request_with_option(send_ping(), PeerRequestOptions::no_options())
                    .await
                    .unwrap(),
            );
        }
        for _ in 0..handles.len() {
            assert!(matches!(
                sends.recv().await.unwrap(),
                JsonRpcMessage::Request(_)
            ));
        }
        let mut extra = Box::pin(
            service.send_request_with_option(send_ping(), PeerRequestOptions::no_options()),
        );
        assert!(futures::poll!(extra.as_mut()).is_pending());
        service.try_cancel_request(handles[0].id.clone(), None);
        let outbound = tokio::time::timeout(Duration::from_secs(1), sends.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outbound, JsonRpcMessage::Notification(_)));
    }

    #[tokio::test]
    async fn failed_response_send_terminates_service_despite_open_input() {
        let (transport, input, _sends) = fixture(SendMode::FailResponse);
        let service = serve_directly(ProbeService::default(), transport, None);
        input.send(incoming_ping(10)).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), service.waiting())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result, QuitReason::TransportError(error) if error.error.to_string() == "fixture write failed")
        );
    }

    #[test]
    fn response_correlation_does_not_coerce_number_and_string_ids() {
        let number = RequestId::Number(7);
        let string = RequestId::String("7".into());
        let mut pending = HashMap::from([(number.clone(), "number")]);
        assert_eq!(remove_pending_request(&mut pending, &string), None);
        pending.insert(string.clone(), "string");
        assert_eq!(
            remove_pending_request(&mut pending, &string),
            Some("string")
        );
        assert_eq!(
            remove_pending_request(&mut pending, &number),
            Some("number")
        );
    }
}

#[cfg(all(test, feature = "server"))]
mod sep2260_marker_tests {
    use std::sync::Arc;

    use super::*;
    use crate::model::{PingRequest, RequestId, ServerRequest};

    fn ping() -> ServerRequest {
        ServerRequest::PingRequest(PingRequest {
            method: Default::default(),
            extensions: Default::default(),
        })
    }

    async fn send_and_capture(scope: Option<RequestId>) -> <RoleServer as ServiceRole>::Req {
        // peer_info None keeps enforcement non-strict; only the sink message matters.
        let (peer, mut rx) =
            Peer::<RoleServer>::new(Arc::new(AtomicU32RequestIdProvider::default()), None);
        let send = peer.send_request_with_option(ping(), PeerRequestOptions::no_options());
        let _handle = match scope {
            Some(id) => ORIGINATING_REQUEST.scope(id, send).await.unwrap(),
            None => send.await.unwrap(),
        };
        let PeerSinkMessage::Request { request, .. } = rx.recv().await.expect("sink message")
        else {
            panic!("expected a request sink message");
        };
        request
    }

    #[tokio::test]
    async fn outbound_request_carries_originating_id_when_in_scope() {
        let request = send_and_capture(Some(RequestId::Number(7))).await;
        let marker = request
            .extensions()
            .get::<OriginatingRequestId>()
            .expect("marker attached");
        assert_eq!(marker.0, RequestId::Number(7));
    }

    #[tokio::test]
    async fn outbound_request_has_no_marker_outside_scope() {
        let request = send_and_capture(None).await;
        assert!(request.extensions().get::<OriginatingRequestId>().is_none());
    }

    #[test]
    #[expect(
        deprecated,
        reason = "Sampling is deprecated by SEP-2577 but remains the canonical restricted request"
    )]
    fn peer_request_association_maps_stream_origin() {
        use std::collections::HashMap;

        use crate::model::{
            CreateMessageRequest, CreateMessageRequestParams, SamplingMessage, ServerRequest,
        };

        fn sampling(origin: Option<InboundStreamOrigin>) -> ServerRequest {
            let mut request = CreateMessageRequest::new(CreateMessageRequestParams::new(
                vec![SamplingMessage::user_text("hi")],
                16,
            ));
            if let Some(origin) = origin {
                request.extensions.insert(origin);
            }
            ServerRequest::CreateMessageRequest(request)
        }

        let empty: HashMap<RequestId, ()> = HashMap::new();
        let in_flight: HashMap<RequestId, ()> = HashMap::from([(RequestId::Number(7), ())]);

        // No marker (stdio): coarse signal.
        assert_eq!(
            peer_request_association(&sampling(None), &in_flight),
            PeerRequestAssociation::Unknown {
                has_pending_outbound_request: true
            }
        );
        assert_eq!(
            peer_request_association(&sampling(None), &empty),
            PeerRequestAssociation::Unknown {
                has_pending_outbound_request: false
            }
        );
        // Standalone GET stream: unassociated even with requests in flight.
        assert_eq!(
            peer_request_association(
                &sampling(Some(InboundStreamOrigin::Unassociated)),
                &in_flight
            ),
            PeerRequestAssociation::Unassociated
        );
        // Originating POST stream of an in-flight request: associated.
        assert_eq!(
            peer_request_association(
                &sampling(Some(InboundStreamOrigin::OutboundRequest(
                    RequestId::Number(7)
                ))),
                &in_flight
            ),
            PeerRequestAssociation::Associated
        );
        // Stream of a request that is no longer in flight: unassociated.
        assert_eq!(
            peer_request_association(
                &sampling(Some(InboundStreamOrigin::OutboundRequest(
                    RequestId::Number(8)
                ))),
                &in_flight
            ),
            PeerRequestAssociation::Unassociated
        );
    }
}
