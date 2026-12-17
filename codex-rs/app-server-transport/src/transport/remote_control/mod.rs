mod auth;
mod client_tracker;
mod clients;
mod desired_state;
mod enroll;
mod preview;
pub use preview::REMOTE_PREVIEW_FIELD_BYTES;
pub use preview::preview_remote_notification;
mod protocol;
mod segment;
mod server_api;
mod websocket;

use self::auth::load_remote_control_auth;
use self::auth::recover_remote_control_auth;
use self::desired_state::RemoteControlDesiredState;
use self::desired_state::acquire_persistence_lock;
use self::enroll::RemoteControlEnrollment;
use self::enroll::load_persisted_remote_control_enrollment;
use self::enroll::persist_remote_control_enrollment;
use self::server_api::RemoteControlCooldown;
use self::server_api::RemoteControlDeadline;
use self::server_api::enroll_remote_control_server_with_client;
use self::server_api::refresh_remote_control_server_with_client;
use crate::transport::remote_control::websocket::RemoteControlChannels;
use crate::transport::remote_control::websocket::RemoteControlStatusPublisher;
use crate::transport::remote_control::websocket::RemoteControlWebsocket;

pub use self::protocol::ClientId;
pub use self::protocol::remote_control_user_agent;
pub use self::segment::remote_control_response_size_error;
use self::protocol::RemoteControlPairingStatusCode;
use self::protocol::ServerEvent;
use self::protocol::StreamId;
use self::protocol::normalize_remote_control_url;
use super::CHANNEL_CAPACITY;
use super::ControlReserveSender;
use super::TransportEvent;
use super::next_connection_id;
pub(super) use codex_api::X_CODEX_INSTALLATION_ID_HEADER as REMOTE_CONTROL_INSTALLATION_ID_HEADER;
use codex_app_server_protocol_types::RemoteControlClientsListParams;
use codex_app_server_protocol_types::RemoteControlClientsListResponse;
use codex_app_server_protocol_types::RemoteControlClientsRevokeParams;
use codex_app_server_protocol_types::RemoteControlClientsRevokeResponse;
use codex_app_server_protocol_types::RemoteControlConnectionStatus;
use codex_app_server_protocol_types::RemoteControlPairingStartParams;
use codex_app_server_protocol_types::RemoteControlPairingStartResponse;
use codex_app_server_protocol_types::RemoteControlPairingStatusParams;
use codex_app_server_protocol_types::RemoteControlPairingStatusResponse;
use codex_app_server_protocol_types::RemoteControlStatusChangedNotification;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use codex_login::auth::PolicyIdentity;
use codex_login::default_client::create_client_pool_without_request_logging;
use codex_state::StateRuntime;
use futures::FutureExt;
use gethostname::gethostname;
use std::error::Error;
use std::fmt;
use std::io;
use std::ops::Deref;
use std::ops::DerefMut;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::error;
use tracing::info;
use tracing::warn;

fn remote_control_http_clients(factory: HttpClientFactory) -> RouteAwareClientPool {
    create_client_pool_without_request_logging(factory, ClientRouteClass::Api)
}

pub use protocol::rpc_request_key_v1;

/// Timestamp a response at a named output boundary without retaining content.
pub fn observe_remote_response(kind: &str, connection_id: u64, message: &crate::outgoing_message::OutgoingMessage) {
    use crate::outgoing_message::OutgoingMessage;
    if codex_protocol::timing::observations::enabled()
        && matches!(message, OutgoingMessage::Response(_) | OutgoingMessage::Error(_))
    {
        let mut facts = protocol::response_observation(message);
        facts["connection_id"] = connection_id.into();
        let _ = codex_protocol::timing::observations::record(kind, "", "", "", facts);
    }
}

pub struct RemoteControlStartConfig {
    pub remote_control_url: String,
    pub installation_id: String,
    pub policy: RemoteControlPolicy,
    pub http_client_factory: HttpClientFactory,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RemoteControlPolicy {
    #[default]
    Allowed,
    Unresolved,
    DisabledByRequirements,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteControlStartupMode {
    ResolvePersisted,
    DisabledEphemeral,
    EnabledEphemeral,
}

/// Internal marker used by the daemon to disable remote control without requiring a new CLI flag.
pub const REMOTE_CONTROL_DISABLED_ENV_VAR: &str =
    "CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED";

/// Reads and removes the daemon's internal disabled-start marker before worker threads start.
///
/// # Safety
///
/// On non-Windows platforms, no other thread may concurrently read or write the
/// process environment, including through C library calls or dependencies.
/// Call this from single-threaded process startup.
pub unsafe fn take_remote_control_disabled_env() -> bool {
    let disabled =
        std::env::var_os(REMOTE_CONTROL_DISABLED_ENV_VAR).is_some_and(|value| value == "1");
    // SAFETY: The caller excludes concurrent environment access.
    unsafe { std::env::remove_var(REMOTE_CONTROL_DISABLED_ENV_VAR) };
    disabled
}

/// Formats a configured or derived endpoint for diagnostics, never for dispatch.
fn diagnostic_remote_control_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return "<invalid endpoint>".to_owned();
    };
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss")
        || !url.has_host()
        || url.set_password(None).is_err()
        || url.set_username("").is_err()
    {
        return "<invalid endpoint>".to_owned();
    }
    url.set_query(None);
    url.set_fragment(None);
    url.into()
}

pub(super) struct QueuedServerEnvelope {
    pub(super) event: ServerEvent,
    prepared: Option<segment::PreparedServerMessage>,
    pub(super) message_observation_id: Option<uuid::Uuid>,
    pub(super) client_id: ClientId,
    pub(super) stream_id: StreamId,
    pub(super) write_complete_tx: Option<oneshot::Sender<std::time::Instant>>,
    pub(super) delivery_failure: Option<CancellationToken>,
    // Shared by every segment; released only after physical write and ACK (or
    // explicit stream retirement). Admission happens in the per-stream owner.
    pub(super) replay_credit: Arc<ReplayCredit>,
}

pub(super) struct ReplayCredit {
    pub(super) _stream: Option<tokio::sync::OwnedSemaphorePermit>,
    pub(super) _global: tokio::sync::OwnedSemaphorePermit,
    pub(super) _bytes: tokio::sync::OwnedSemaphorePermit,
    pub(super) attempted_frames: std::sync::atomic::AtomicUsize,
}

impl ReplayCredit {
    fn mark_feed_attempted(&self, segment_id: Option<usize>) {
        self.attempted_frames.fetch_max(
            segment_id.unwrap_or_default() + 1,
            std::sync::atomic::Ordering::Release,
        );
    }

    fn feed_attempted(&self, segment_id: Option<usize>) -> bool {
        self.attempted_frames.load(std::sync::atomic::Ordering::Acquire)
            > segment_id.unwrap_or_default()
    }
}

const REPLAY_BYTE_BUDGET: usize = 512 * 1024 * 1024;
const STATUS_REPLAY_BYTE_BUDGET: usize = 8 * 1024 * 1024;
const STATUS_REPLAY_SLOTS: usize = 16;

// Default-off observations of the actual disable owner, not public send clocks.
// Full digests bind the private workload's request/account identities without
// recording credentials, account names or message bodies.
struct DisableObservation(u64);

impl DisableObservation {
    fn new(request_id: Option<&str>) -> Option<Self> {
        let request_id = request_id?;
        let probe = codex_protocol::timing::client_probe::enabled();
        if !probe {
            return None;
        }
        let observation = Self(codex_protocol::timing::client_probe::key(request_id));
        observation.record(700, Some(request_id), false);
        Some(observation)
    }

    fn record(&self, stage: u64, identity: Option<&str>, committed: bool) {
        use sha2::Digest;
        let values = identity
            .map(|identity| {
                let digest = sha2::Sha256::digest(identity.as_bytes());
                let (words, _) = digest.as_slice().as_chunks::<8>();
                std::array::from_fn(|index| u64::from_be_bytes(words[index]))
            })
            .unwrap_or([0, 0, 0, u64::from(committed)]);
        codex_protocol::timing::client_probe::record(
            stage, 0, u64::from(committed), 0, self.0, values,
        );
    }
}

fn replay_byte_cost(message_bytes: usize, client: &ClientId, stream: &StreamId) -> Option<u32> {
    // Account for base64 and escaped routing/metadata for each possible frame.
    // Use the same size layout as the writer, with its largest possible
    // sequence number, rather than charging all messages for 1,024 frames.
    let segments = segment::server_message_replay_segments(message_bytes, client, stream);
    let frame_overhead = segment::server_routing_bytes(client, stream).checked_add(4096 - 256)?;
    let bytes = message_bytes.checked_mul(2)?
        .checked_add(frame_overhead.checked_mul(segments)?)?;
    (bytes <= REPLAY_BYTE_BUDGET / 2).then(|| u32::try_from(bytes).ok()).flatten()
}

fn status_replay_byte_cost(client: &ClientId, stream: &StreamId) -> Option<u32> {
    // Pong has no application body or segmentation; only the two escaped
    // routing identifiers and fixed envelope overhead are retained.
    let bytes = client.0.len().checked_add(stream.0.len())?.checked_mul(6)?.checked_add(256)?;
    (bytes <= STATUS_REPLAY_BYTE_BUDGET).then(|| u32::try_from(bytes).ok()).flatten()
}

#[derive(Clone)]
pub struct RemoteControlHandle {
    policy: Arc<watch::Sender<RemoteControlPolicyDecision>>,
    worker_stopped: CancellationToken,
    desired_state_tx: Arc<watch::Sender<RemoteControlDesiredState>>,
    desired_state_rpc_lock: Arc<Semaphore>,
    desired_state_persistence_lock: Arc<Semaphore>,
    status_tx: Arc<watch::Sender<RemoteControlStatusChangedNotification>>,
    state_db: Option<Arc<StateRuntime>>,
    remote_control_url: String,
    current_enrollment: CurrentRemoteControlEnrollment,
    pairing_persistence_key: RemoteControlPairingPersistenceKey,
    pairing_persistence_key_required: bool,
    auth_manager: Arc<AuthManager>,
    http_clients: RouteAwareClientPool,
}

#[derive(Clone, Copy)]
enum RemoteControlHttpClientSource<'a> {
    Pool(&'a RouteAwareClientPool, &'a RemoteControlEnrollmentState),
}

impl<'a> RemoteControlHttpClientSource<'a> {
    fn request_state(self) -> &'a RemoteControlEnrollmentState {
        match self {
            Self::Pool(_, state) => state,
        }
    }

    async fn client_for_url(self, url: &str) -> io::Result<RouteAwareClientPool> {
        match self {
            Self::Pool(http_clients, _) => http_clients
                .client_for_url(url)
                .await
                .map_err(io::Error::other),
        }
    }
}

// Pairing and websocket connect share one selected server so they cannot enroll or replace
// different persisted rows while either path is awaiting backend I/O.
type CurrentRemoteControlEnrollment = Arc<RemoteControlEnrollmentState>;
type RemoteControlPairingPersistenceKey = watch::Sender<Option<String>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoteControlEnrollmentSelection {
    ReuseOrCreate,
    ReplaceExisting,
}

struct RemoteControlEnrollmentState {
    enrollment: StdMutex<Option<RemoteControlEnrollment>>,
    selection_changed: watch::Sender<()>,
    client_activity: StdMutex<Arc<client_tracker::ClientActivity>>,
    lock: Arc<Semaphore>,
    persistence_tasks: StdMutex<TaskTracker>,
    persistence_shutdown: CancellationToken,
    lifecycle: StdMutex<Arc<RemoteControlLifecycle>>,
    retry_after: StdMutex<RemoteControlCooldown>,
    request_policy: watch::Receiver<RemoteControlPolicyDecision>,
    request_auth_manager: Arc<AuthManager>,
}

struct RemoteControlLifecycle {
    retired: AtomicBool,
    retirement_wake: CancellationToken,
}

impl RemoteControlLifecycle {
    fn new() -> Self {
        Self {
            retired: AtomicBool::new(false),
            retirement_wake: CancellationToken::new(),
        }
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }
}

#[derive(Debug)]
struct RemoteControlServiceDeferred {
    retry_at: Option<time::OffsetDateTime>,
    diagnostic: Option<String>,
}

impl RemoteControlServiceDeferred {
    fn new(retry_at: Option<time::OffsetDateTime>) -> Self {
        Self {
            retry_at,
            diagnostic: None,
        }
    }

    fn from_response(retry_at: Option<time::OffsetDateTime>, diagnostic: String) -> io::Error {
        io::Error::other(Self {
            retry_at,
            diagnostic: Some(diagnostic),
        })
    }
}

impl fmt::Display for RemoteControlServiceDeferred {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(diagnostic) = &self.diagnostic {
            return f.write_str(diagnostic);
        }
        match self.retry_at {
            Some(deadline) => write!(f, "remote control service deferred until {deadline}"),
            None => f.write_str("remote control service is temporarily unavailable"),
        }
    }
}

impl Error for RemoteControlServiceDeferred {}

/// Stable wire reason and optional RFC3339 deadline; no service body or credential data.
pub fn remote_control_retry_details(error: &io::Error) -> Option<(&'static str, Option<String>)> {
    if error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<enroll::ExpiredPairingCode>)
    {
        return Some(("remoteControlPairingCodeExpired", None));
    }
    let service_deadline = error.get_ref()
        .and_then(|cause| cause.downcast_ref::<RemoteControlServiceDeferred>())
        .map(|deferred| deferred.retry_at)
        .or_else(|| server_api::retryable_service_deadline(error));
    if let Some(deadline) = service_deadline {
        let retry_at = deadline.and_then(|at| at.format(&time::format_description::well_known::Rfc3339).ok());
        return Some((if retry_at.is_some() { "remoteControlCooldown" } else { "remoteControlServiceUnavailable" }, retry_at));
    }
    (error.kind() == io::ErrorKind::WouldBlock).then_some(("remoteControlAuthPending", None))
}

impl RemoteControlEnrollmentState {
    fn new(
        enrollment: Option<RemoteControlEnrollment>,
        request_policy: watch::Receiver<RemoteControlPolicyDecision>,
        request_auth_manager: Arc<AuthManager>,
        persistence_shutdown: CancellationToken,
    ) -> Self {
        Self {
            enrollment: StdMutex::new(enrollment),
            selection_changed: watch::Sender::new(()),
            client_activity: StdMutex::default(),
            lock: Arc::new(Semaphore::new(1)),
            persistence_tasks: StdMutex::new(TaskTracker::new()),
            persistence_shutdown,
            lifecycle: StdMutex::new(Arc::new(RemoteControlLifecycle::new())),
            retry_after: StdMutex::new(RemoteControlCooldown::default()),
            request_policy,
            request_auth_manager,
        }
    }

    fn retry_after(&self) -> Option<RemoteControlDeadline> {
        self.retry_after
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_deadline()
    }

    fn admit_request(&self) -> io::Result<()> {
        // HTTP-client preparation can await after the public operation's first
        // check. Revalidate at the actual shared backend admission boundary.
        if !policy_admits_current_identity(&self.request_policy, &self.request_auth_manager) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "remote control request denied by managed policy"));
        }
        if let Some(deadline) = self.retry_after() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                RemoteControlServiceDeferred::new(Some(deadline.reported_at())),
            ));
        }
        Ok(())
    }

    fn record_retry_after(
        &self,
        status: axum::http::StatusCode,
        headers: &axum::http::HeaderMap,
    ) -> Option<time::OffsetDateTime> {
        self.record_retry_after_deadline(status, headers)
            .map(RemoteControlDeadline::reported_at)
    }

    // Parse relative advice once at headers so diagnostics cannot move its deadline.
    fn record_retry_after_deadline(
        &self,
        status: axum::http::StatusCode,
        headers: &axum::http::HeaderMap,
    ) -> Option<RemoteControlDeadline> {
        let retry_at = server_api::parse_retry_after(headers);
        if server_api::is_retryable_service_status(status)
            && let Some(deadline) = retry_at
        {
            self.retry_after
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(deadline);
        }
        retry_at
    }

    async fn lock(self: &Arc<Self>) -> RemoteControlEnrollmentLease<'_> {
        let lifecycle = self.lifecycle();
        let permit = match self.lock.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => unreachable!("remote control enrollment lock should stay open"),
        };
        RemoteControlEnrollmentLease {
            state: self,
            enrollment: self.snapshot(),
            dirty: false,
            lifecycle,
            permit: Arc::new(permit),
        }
    }

    fn persistence_epoch(&self, lifecycle: &RemoteControlLifecycle) -> io::Result<u64> {
        self.request_auth_manager.with_policy_identity(|identity| {
            if !policy_admits(*self.request_policy.borrow(), identity) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    RemoteControlDisabledByRequirements,
                ));
            }
            if lifecycle.is_retired() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "remote control operation retired by disable",
                ));
            }
            Ok(identity.current_epoch)
        })?
    }

    async fn run_persistence<G, T>(
        self: &Arc<Self>,
        lifecycle: Option<&Arc<RemoteControlLifecycle>>,
        guards: G,
        operation: impl Future<Output = io::Result<T>> + Send + 'static,
    ) -> io::Result<(G, T)>
    where
        G: Send + 'static,
        T: Send + 'static,
    {
        let fence = lifecycle
            .map(|lifecycle| {
                self.persistence_epoch(lifecycle)
                    .map(|epoch| (lifecycle.clone(), epoch))
            })
            .transpose()?;
        let (reply, result) = oneshot::channel();
        {
            let tasks = self
                .persistence_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.persistence_shutdown.is_cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    RemoteControlUnavailable,
                ));
            }
            let state = self.clone();
            // SQLx may still step a queued statement after dropping its receiver.
            // Only the owner awaits SQLx; cancellation drops the RPC/socket waiter,
            // not this task or its ordering permits.
            tasks.spawn(async move {
                if reply.is_closed() {
                    return;
                }
                let settled = async {
                    if state.persistence_shutdown.is_cancelled() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            RemoteControlUnavailable,
                        ));
                    }
                    if let Some((lifecycle, epoch)) = &fence
                        && state.persistence_epoch(lifecycle)? != *epoch
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "remote control policy identity changed",
                        ));
                    }
                    if reply.is_closed() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    let value = operation.await?;
                    Ok((guards, value))
                }
                .await;
                let _ = reply.send(settled);
            });
        }
        result.await.map_err(io::Error::other)?
    }

    async fn drain_persistence(&self) {
        let tasks = {
            let tasks = self
                .persistence_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Serialize closing the drain with registration. Actual shutdown
            // rejects new writes; an unexpected socket exit alone must not
            // prevent a still-running app server from durably disabling.
            tasks.close();
            tasks.clone()
        };
        tasks.wait().await;
    }

    // Called while the selected enrollment is locked. A replaced socket
    // can still drain into its old table, never into another enrollment's.
    fn client_activity(&self) -> Arc<client_tracker::ClientActivity> {
        self.client_activity.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn snapshot(&self) -> Option<RemoteControlEnrollment> {
        self.enrollment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn if_selected(&self, expected: &RemoteControlEnrollment, publish: impl FnOnce()) -> bool {
        let current = self.enrollment.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !current.as_ref().is_some_and(|current| same_remote_control_enrollment(current, expected)) {
            return false;
        }
        publish();
        true
    }

    fn lifecycle(&self) -> Arc<RemoteControlLifecycle> {
        self.lifecycle.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn retire_lifecycle_if<T>(
        &self,
        should_retire: impl FnOnce() -> bool,
        commit: impl FnOnce() -> T,
    ) -> Option<T> {
        let (retired, result) = {
            let mut lifecycle = self.lifecycle.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !should_retire() {
                return None;
            }
            lifecycle.retired.store(true, Ordering::Release);
            let retired = std::mem::replace(&mut *lifecycle, Arc::new(RemoteControlLifecycle::new()));
            (retired, commit())
        };
        // Cancellation can invoke wakers synchronously. The retired flag already
        // fences old work; notify its waiters only after releasing the commit lock.
        retired.retirement_wake.cancel();
        Some(result)
    }
}

struct RemoteControlEnrollmentLease<'a> {
    state: &'a CurrentRemoteControlEnrollment,
    enrollment: Option<RemoteControlEnrollment>,
    dirty: bool,
    lifecycle: Arc<RemoteControlLifecycle>,
    permit: Arc<OwnedSemaphorePermit>,
}

impl Deref for RemoteControlEnrollmentLease<'_> {
    type Target = Option<RemoteControlEnrollment>;

    fn deref(&self) -> &Self::Target {
        &self.enrollment
    }
}

impl DerefMut for RemoteControlEnrollmentLease<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.dirty = true;
        &mut self.enrollment
    }
}

impl Drop for RemoteControlEnrollmentLease<'_> {
    fn drop(&mut self) {
        if !self.dirty {
            return;
        }
        let mut current = self.state.enrollment.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = self.enrollment.take();
        let changed = match (current.as_ref(), next.as_ref()) {
            (Some(current), Some(next)) => !same_remote_control_enrollment(current, next),
            (None, None) => false,
            _ => true,
        };
        if changed {
            *self.state.client_activity.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Arc::default();
        }
        *current = next;
        drop(current);
        if changed {
            self.state.selection_changed.send_modify(|()| {});
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteControlUnavailable;

impl fmt::Display for RemoteControlUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "remote control worker or state database is unavailable"
        )
    }
}

impl Error for RemoteControlUnavailable {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteControlDisabledByRequirements;

impl fmt::Display for RemoteControlDisabledByRequirements {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "remote control is disabled by managed requirements")
    }
}

impl Error for RemoteControlDisabledByRequirements {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteControlEnableError {
    Unavailable(RemoteControlUnavailable),
    DisabledByRequirements(RemoteControlDisabledByRequirements),
}

impl fmt::Display for RemoteControlEnableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(err) => err.fmt(f),
            Self::DisabledByRequirements(err) => err.fmt(f),
        }
    }
}

impl Error for RemoteControlEnableError {}

/// Managed-requirements decision for remote control and the policy epoch it was made for.
pub(super) type RemoteControlPolicyDecision = (RemoteControlPolicy, Option<u64>);

/// Whether `decision` admits remote control at the current policy epoch. Managed requirements
/// are fetched per account, so a decision made before the current identity completed a missing
/// account id needs a re-check first.
fn policy_admits(decision: RemoteControlPolicyDecision, identity: PolicyIdentity) -> bool {
    decision == (RemoteControlPolicy::Allowed, Some(identity.current_epoch))
}

/// Whether `decision` was made for the current authenticated identity, possibly before that
/// identity completed a missing account id within its login lifecycle.
fn policy_decided_for_identity(
    decision: RemoteControlPolicyDecision,
    identity: PolicyIdentity,
) -> bool {
    decision.1.is_some_and(|epoch| identity.includes(epoch))
}

/// Whether the decision published on `policy` admits remote control for the current identity.
fn policy_admits_current_identity(
    policy: &watch::Receiver<RemoteControlPolicyDecision>,
    auth_manager: &AuthManager,
) -> bool {
    auth_manager
        .with_policy_identity(|identity| policy_admits(*policy.borrow(), identity))
        .unwrap_or(false)
}

impl RemoteControlHandle {
    async fn run_with_lifecycle<T>(
        &self,
        lifecycle: &RemoteControlLifecycle,
        operation: impl std::future::Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let interrupted = || {
            io::Error::new(
                io::ErrorKind::Interrupted,
                "remote control operation retired by disable",
            )
        };
        if lifecycle.is_retired() {
            return Err(interrupted());
        }
        tokio::select! {
            biased;
            _ = lifecycle.retirement_wake.cancelled() => Err(interrupted()),
            result = operation => {
                if lifecycle.is_retired() {
                    return Err(interrupted());
                }
                result
            }
        }
    }

    pub fn ensure_remote_control_allowed(&self) -> Result<(), RemoteControlDisabledByRequirements> {
        let admitted = self
            .auth_manager
            .with_policy_identity(|identity| policy_admits(*self.policy.borrow(), identity))
            .unwrap_or(false);
        if admitted {
            Ok(())
        } else {
            Err(RemoteControlDisabledByRequirements)
        }
    }

    pub fn policy_auth_epoch(&self) -> io::Result<u64> {
        self.auth_manager
            .policy_auth_snapshot()
            .map(|(epoch, _)| epoch)
    }

    /// Records a managed-requirements decision computed at policy epoch `epoch` and ignores one
    /// computed for another identity, or for an earlier epoch of this identity than the recorded
    /// decision, so a late result cannot override a newer one. A decision computed before the
    /// current identity completed its account id cannot admit remote control until one for the
    /// current epoch replaces it, but a denial still disables remote control at once.
    /// Returns whether the requirements decision was recorded for the current epoch.
    pub fn update_policy(&self, epoch: u64, policy: RemoteControlPolicy) -> bool {
        self.auth_manager
            .with_policy_identity(|identity| {
                if !identity.includes(epoch) {
                    return false;
                }
                let recorded = self.policy.send_if_modified(|decision| {
                    let superseded = decision
                        .1
                        .is_some_and(|decided| identity.includes(decided) && decided > epoch);
                    if !superseded {
                        *decision = (policy, Some(epoch));
                    }
                    !superseded
                });
                if recorded {
                    if policy == RemoteControlPolicy::Allowed {
                        let decision = self.policy.borrow();
                        if policy_admits(*decision, identity) {
                            self.desired_state_tx.send_if_modified(|state| {
                                let RemoteControlDesiredState::DeferredStartup(mode) = *state else {
                                    return false;
                                };
                                *state = RemoteControlDesiredState::from_startup_mode(mode);
                                true
                            });
                        }
                    } else {
                        self.transition_disabled();
                    }
                }
                recorded && identity.current_epoch == epoch
            })
            .unwrap_or(false)
    }

    /// Whether the current auth epoch still needs a managed-requirements decision.
    /// Until that decision is recorded, the existing admission fence rejects remote use.
    pub fn policy_recheck_pending(&self) -> bool {
        self.auth_manager
            .with_policy_identity(|identity| self.policy.borrow().1 != Some(identity.current_epoch))
            .unwrap_or(false)
    }

    fn ensure_remote_control_allowed_io(&self) -> io::Result<()> {
        self.ensure_remote_control_allowed()
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err))
    }

    fn with_current_operation_policy<T>(
        &self,
        epoch: u64,
        complete: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        self.auth_manager.with_policy_identity(|identity| {
            if identity.current_epoch != epoch {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "remote control policy identity changed",
                ));
            }
            if !policy_admits(*self.policy.borrow(), identity) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    RemoteControlDisabledByRequirements,
                ));
            }
            complete()
        })?
    }

    // No auth or policy guard spans I/O. Identity/denial changes retire the
    // caller rather than admitting its late result. An already-owned SQLite
    // mutation still settles under its ordering permits.
    async fn run_with_policy<T>(
        &self,
        operation: impl std::future::Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let mut auth_changes = self.auth_manager.auth_change_receiver();
        let mut desired_changes = self.desired_state_tx.subscribe();
        let mut policy_changes = self.policy.subscribe();
        let epoch = self.policy_auth_epoch()?;
        self.with_current_operation_policy(epoch, || Ok(()))?;
        tokio::pin!(operation);
        loop {
            tokio::select! {
                biased;
                changed = auth_changes.changed() => {
                    if changed.is_err() {
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, "remote control authentication monitor stopped"));
                    }
                    self.with_current_operation_policy(epoch, || Ok(()))?;
                }
                _ = desired_changes.changed() => self.with_current_operation_policy(epoch, || Ok(()))?,
                changed = policy_changes.changed() => {
                    if changed.is_err() {
                        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "remote control policy monitor stopped"));
                    }
                    self.with_current_operation_policy(epoch, || Ok(()))?;
                }
                result = &mut operation => {
                    return self.with_current_operation_policy(epoch, || result);
                }
            }
        }
    }

    pub fn enable_ephemeral(
        &self,
    ) -> Result<RemoteControlStatusChangedNotification, RemoteControlEnableError> {
        self.enable_with_preference(/*persistence_preference*/ None)
    }

    fn enable_with_preference(
        &self,
        persistence_preference: Option<bool>,
    ) -> Result<RemoteControlStatusChangedNotification, RemoteControlEnableError> {
        self.auth_manager
            .with_policy_identity(|identity| {
                let _lifecycle_commit = self.current_enrollment.lifecycle.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.enable_with_preference_at_identity(identity, persistence_preference)
            })
            .map_err(|_| {
                RemoteControlEnableError::DisabledByRequirements(
                    RemoteControlDisabledByRequirements,
                )
            })?
    }

    // The caller must retain with_policy_identity's auth guard through this commit.
    // Durable enable acquires auth before lifecycle, matching policy denial, and
    // must not re-enter AuthManager while holding the lifecycle commit guard.
    fn enable_with_preference_at_identity(
        &self,
        identity: PolicyIdentity,
        persistence_preference: Option<bool>,
    ) -> Result<RemoteControlStatusChangedNotification, RemoteControlEnableError> {
        // Holding the decision orders a concurrent denial before or after this enable.
        let decision = self.policy.borrow();
        if !policy_admits(*decision, identity) {
            return Err(RemoteControlEnableError::DisabledByRequirements(
                RemoteControlDisabledByRequirements,
            ));
        }

        if self.worker_stopped.is_cancelled() {
            return Err(RemoteControlEnableError::Unavailable(RemoteControlUnavailable));
        }
        if self.state_db.is_none() {
            warn!(
                "remote control cannot be enabled because sqlite state db is unavailable"
            );
            return Err(RemoteControlEnableError::Unavailable(
                RemoteControlUnavailable,
            ));
        }

        let mut effective_persistence_preference = persistence_preference;
        let desired_state_changed = self.desired_state_tx.send_if_modified(|state| {
            if effective_persistence_preference.is_none()
                && matches!(
                    *state,
                    RemoteControlDesiredState::Enabled {
                        persistence_preference: Some(true)
                    }
                )
            {
                effective_persistence_preference = Some(true);
            }
            let next_state = RemoteControlDesiredState::Enabled {
                persistence_preference: effective_persistence_preference,
            };
            let changed = *state != next_state;
            *state = next_state;
            changed
        });

        let status = self.status();
        info!(
            desired_state_changed,
            ?effective_persistence_preference,
            current_status = ?status.status,
            environment_id = ?status.environment_id,
            installation_id = %status.installation_id,
            server_name = %status.server_name,
            "remote control enable requested"
        );
        // The worker may publish Connected after the diagnostic snapshot above.
        // Decide the transition under the same watch lock as publication.
        self.status_tx.send_if_modified(|status| {
            if self.worker_stopped.is_cancelled()
                || matches!(status.status, RemoteControlConnectionStatus::Connected | RemoteControlConnectionStatus::Connecting)
            {
                return false;
            }
            *status = remote_control_status_with_connection_status(status, RemoteControlConnectionStatus::Connecting);
            true
        });
        if self.worker_stopped.is_cancelled() {
            return Err(RemoteControlEnableError::Unavailable(RemoteControlUnavailable));
        }
        Ok(self.status())
    }

    pub async fn disable(
        &self,
        app_server_client_name: Option<&str>,
    ) -> io::Result<RemoteControlStatusChangedNotification> {
        self.disable_observed(app_server_client_name, None).await
    }

    pub async fn disable_observed(
        &self,
        app_server_client_name: Option<&str>,
        request_id: Option<&str>,
    ) -> io::Result<RemoteControlStatusChangedNotification> {
        let observation = DisableObservation::new(request_id);
        self.ensure_remote_control_allowed_io()?;
        let epoch = self.policy_auth_epoch()?;
        // Join the fair RPC gate before publishing Disabled: an enable that sees the
        // new lifecycle must queue behind this write. Poll only once, without waiting
        // for a held permit. A cooperative-budget yield must not skip registration.
        let mut transition = std::pin::pin!(self.desired_state_rpc_lock.clone().acquire_owned());
        let queued = tokio::task::unconstrained(async { futures::poll!(transition.as_mut()) }).await;
        // Retire the old generation without waiting for auth, either gate, or storage.
        let disabled = self.with_current_operation_policy(epoch, || Ok(self.transition_disabled()))?;
        // Capture the account while queued, not after an unrelated writer
        // settles. A later login must not retarget an already admitted write.
        let (account_id, transition) = tokio::try_join!(
            async {
                let auth = load_remote_control_auth(&self.auth_manager).await?;
                if self.policy_auth_epoch()? != epoch {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "remote control identity changed before disable persistence",
                    ));
                }
                if let Some(probe) = &observation {
                    probe.record(701, Some(&auth.account_id), false);
                }
                Ok(auth.account_id)
            },
            async {
                match queued {
                    std::task::Poll::Ready(permit) => permit,
                    std::task::Poll::Pending => transition.await,
                }
                .map_err(io::Error::other)
            },
        )?;
        let persistence = acquire_persistence_lock(&self.desired_state_persistence_lock).await;
        if let Some(probe) = &observation {
            probe.record(702, None, false);
            probe.record(703, Some(&account_id), false);
        }
        let _guards = self
            .persist_disabled_preference(
                app_server_client_name,
                &account_id,
                transition,
                persistence,
            )
            .await?;
        if let Some(probe) = &observation {
            probe.record(704, Some(&account_id), true);
            probe.record(705, None, true);
        }
        Ok(disabled)
    }

    pub async fn disable_ephemeral(&self) -> RemoteControlStatusChangedNotification {
        self.transition_disabled()
    }

    fn transition_disabled(&self) -> RemoteControlStatusChangedNotification {
        self.current_enrollment
            .retire_lifecycle_if(|| true, || self.publish_disabled())
            .unwrap_or_else(|| self.status())
    }

    fn publish_disabled(&self) -> RemoteControlStatusChangedNotification {
        let desired_state_changed = self.desired_state_tx.send_if_modified(|state| {
            let changed = *state != RemoteControlDesiredState::Disabled;
            *state = RemoteControlDesiredState::Disabled;
            changed
        });
        let status = self.status();
        info!(
            desired_state_changed,
            current_status = ?status.status,
            environment_id = ?status.environment_id,
            installation_id = %status.installation_id,
            server_name = %status.server_name,
            "remote control disable requested"
        );
        self.publish_status(RemoteControlConnectionStatus::Disabled)
    }

    async fn persist_disabled_preference(
        &self,
        app_server_client_name: Option<&str>,
        account_id: &str,
        transition: OwnedSemaphorePermit,
        persistence: OwnedSemaphorePermit,
    ) -> io::Result<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let state_db = self
            .state_db
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, RemoteControlUnavailable))?;
        let remote_control_target = normalize_remote_control_url(&self.remote_control_url)?;
        let app_server_client_name = self.pairing_persistence_key(app_server_client_name)?;
        let account_id = account_id.to_string();
        let (guards, ()) = self
            .current_enrollment
            .run_persistence(/*lifecycle*/ None, (transition, persistence), async move {
                state_db
                    .set_remote_control_enabled(
                        &remote_control_target.websocket_url,
                        &account_id,
                        app_server_client_name.as_deref(),
                        /*remote_control_enabled*/ false,
                    )
                    .await
                    .map_err(io::Error::other)?;
                Ok(())
            })
            .await?;
        Ok(guards)
    }

    pub fn status(&self) -> RemoteControlStatusChangedNotification {
        self.status_tx.borrow().clone()
    }

    pub fn status_receiver(&self) -> watch::Receiver<RemoteControlStatusChangedNotification> {
        self.status_tx.subscribe()
    }

    pub async fn start_pairing(
        &self,
        params: RemoteControlPairingStartParams,
        app_server_client_name: Option<&str>,
    ) -> io::Result<RemoteControlPairingStartResponse> {
        self.run_with_policy(async {
            self.ensure_remote_control_allowed_io()?;
            if !self.desired_state_tx.borrow().is_enabled() {
                return Err(Self::pairing_disabled_error());
            }
            self.start_pairing_with_source(
                RemoteControlHttpClientSource::Pool(&self.http_clients, &self.current_enrollment),
                params,
                app_server_client_name,
            )
            .await
        })
        .await
    }


    async fn start_pairing_with_source(
        &self,
        http_clients: RemoteControlHttpClientSource<'_>,
        params: RemoteControlPairingStartParams,
        app_server_client_name: Option<&str>,
    ) -> io::Result<RemoteControlPairingStartResponse> {
        let lifecycle = self.current_enrollment.lifecycle();
        self.run_with_lifecycle(&lifecycle, self.start_pairing_inner(http_clients, params, app_server_client_name)).await
    }

    async fn start_pairing_inner(
        &self,
        http_clients: RemoteControlHttpClientSource<'_>,
        params: RemoteControlPairingStartParams,
        app_server_client_name: Option<&str>,
    ) -> io::Result<RemoteControlPairingStartResponse> {
        let mut auth = load_remote_control_auth(&self.auth_manager).await?;
        let status = self.status();
        let installation_id = status.installation_id;
        let app_server_client_name = self.pairing_persistence_key(app_server_client_name)?;
        let app_server_client_name = app_server_client_name.as_deref();
        let mut current_enrollment = self.current_enrollment.lock().await;
        let mut enrollment = self
            .load_or_enroll_pairing_server(
                http_clients,
                &mut current_enrollment,
                &mut auth,
                &installation_id,
                &status.server_name,
                app_server_client_name,
                RemoteControlEnrollmentSelection::ReuseOrCreate,
            )
            .await?;
        if enrollment.should_refresh_server_token() {
            self
                .refresh_or_replace_pairing_enrollment(
                    http_clients,
                    &mut current_enrollment,
                    &mut auth,
                    &installation_id,
                    &status.server_name,
                    app_server_client_name,
                    &mut enrollment,
                )
                .await?;
        }
        let pairing_request = || protocol::StartRemoteControlPairingRequest {
            manual_code: params.manual_code,
        };
        // The request does not hold the mutation lease; credential repair reacquires it.
        // A completed response is checked against the committed selection below.
        drop(current_enrollment);
        let response = start_pairing_request(http_clients, &enrollment, pairing_request()).await;
        let response = match response {
            Err(err) if enroll::pairing_error_requires_server_token_refresh(&err) => {
                let (mut current_enrollment, current, token_changed) =
                    self.pairing_response_enrollment(&enrollment).await?;
                enrollment = current;
                if !token_changed && enroll::pairing_error_rejected_server_token(&err) {
                    clear_pairing_server_token(&mut current_enrollment, &mut enrollment)?;
                }
                if enrollment.should_refresh_server_token() {
                    self.refresh_or_replace_pairing_enrollment(
                        http_clients,
                        &mut current_enrollment,
                        &mut auth,
                        &installation_id,
                        &status.server_name,
                        app_server_client_name,
                        &mut enrollment,
                    )
                    .await?;
                }
                drop(current_enrollment);
                start_pairing_request(http_clients, &enrollment, pairing_request()).await
            }
            Err(err) if enroll::is_missing_remote_app_server(&err) => {
                let (mut current_enrollment, current, token_changed) =
                    self.pairing_response_enrollment(&enrollment).await?;
                enrollment = current;
                // A delayed response cannot invalidate a newer bearer.
                if !token_changed {
                    enrollment = self
                        .load_or_enroll_pairing_server(
                            http_clients,
                            &mut current_enrollment,
                            &mut auth,
                            &installation_id,
                            &status.server_name,
                            app_server_client_name,
                            RemoteControlEnrollmentSelection::ReplaceExisting,
                        )
                        .await?;
                }
                drop(current_enrollment);
                start_pairing_request(http_clients, &enrollment, pairing_request()).await
            }
            response => response,
        };
        if let Err(err) = &response {
            if enroll::is_missing_remote_app_server(err) {
                return Err(pairing_unavailable_error());
            }
            if err.kind() == io::ErrorKind::PermissionDenied {
                if enroll::pairing_error_rejected_server_token(err) {
                    let (mut current_enrollment, mut current, token_changed) =
                        self.pairing_response_enrollment(&enrollment).await?;
                    if !token_changed {
                        clear_pairing_server_token(&mut current_enrollment, &mut current)?;
                    }
                }
                return Err(pairing_unavailable_error());
            }
        }
        self.validate_pairing_response(&enrollment).await?;
        let response = response?;
        // Validation can await account resolution after the HTTP receipt check.
        enroll::ensure_pairing_code_unexpired(response.expires_at)?;
        Ok(response)
    }

    // All refresh paths share one missing-enrollment recovery while holding the
    // caller's enrollment lease. The result reports whether the server changed.
    #[allow(clippy::too_many_arguments)]
    async fn refresh_or_replace_pairing_enrollment(
        &self,
        http_clients: RemoteControlHttpClientSource<'_>,
        current_enrollment: &mut RemoteControlEnrollmentLease<'_>,
        auth: &mut auth::RemoteControlConnectionAuth,
        installation_id: &str,
        server_name: &str,
        app_server_client_name: Option<&str>,
        enrollment: &mut RemoteControlEnrollment,
    ) -> io::Result<bool> {
        let result = refresh_pairing_enrollment(
            http_clients,
            current_enrollment,
            &self.auth_manager,
            auth,
            installation_id,
            enrollment,
        )
        .await;
        if result
            .as_ref()
            .is_err_and(enroll::is_missing_remote_app_server)
        {
            *enrollment = self
                .load_or_enroll_pairing_server(
                    http_clients,
                    current_enrollment,
                    auth,
                    installation_id,
                    server_name,
                    app_server_client_name,
                    RemoteControlEnrollmentSelection::ReplaceExisting,
                )
                .await?;
            return Ok(true);
        }
        result.map(|()| false)
    }

    // Pairing enrollment intentionally carries the selected server and persistence context.
    #[allow(clippy::too_many_arguments)]
    async fn load_or_enroll_pairing_server(
        &self,
        http_clients: RemoteControlHttpClientSource<'_>,
        current_enrollment: &mut RemoteControlEnrollmentLease<'_>,
        auth: &mut auth::RemoteControlConnectionAuth,
        installation_id: &str,
        server_name: &str,
        app_server_client_name: Option<&str>,
        selection: RemoteControlEnrollmentSelection,
    ) -> io::Result<RemoteControlEnrollment> {
        let (enrollment, created) = self
            .load_or_enroll_server_with_source(
                http_clients,
                current_enrollment,
                auth,
                installation_id,
                server_name,
                app_server_client_name,
                selection,
            )
            .await?;
        if !created {
            publish_current_enrollment(current_enrollment, &enrollment);
            return Ok(enrollment);
        }

        let state_db = self
            .state_db
            .as_deref()
            .ok_or_else(pairing_unavailable_error)?;
        let persistence = acquire_persistence_lock(&self.desired_state_persistence_lock).await;
        let persistence_preference = match *self.desired_state_tx.borrow() {
            RemoteControlDesiredState::Enabled {
                persistence_preference,
            } => persistence_preference,
            RemoteControlDesiredState::Unknown | RemoteControlDesiredState::Disabled
            | RemoteControlDesiredState::DeferredStartup(_) => {
                return Err(Self::pairing_disabled_error());
            }
        };
        let _persistence = persist_remote_control_enrollment(
            current_enrollment,
            state_db,
            &enrollment.remote_control_target,
            &auth.account_id,
            app_server_client_name,
            &enrollment,
            persistence_preference,
            persistence,
        )
        .await?;
        publish_current_enrollment(current_enrollment, &enrollment);
        Ok(enrollment)
    }

    // Server selection must keep all enrollment identity inputs in one atomic decision.
    #[allow(clippy::too_many_arguments)]
    async fn load_or_enroll_server_with_source(
        &self,
        http_clients: RemoteControlHttpClientSource<'_>,
        current_enrollment: &Option<RemoteControlEnrollment>,
        auth: &mut auth::RemoteControlConnectionAuth,
        installation_id: &str,
        server_name: &str,
        app_server_client_name: Option<&str>,
        selection: RemoteControlEnrollmentSelection,
    ) -> io::Result<(RemoteControlEnrollment, bool)> {
        let remote_control_target = normalize_remote_control_url(&self.remote_control_url)?;
        match selection {
            RemoteControlEnrollmentSelection::ReuseOrCreate => {
                if let Some(enrollment) = current_enrollment
                    .as_ref()
                    .filter(|enrollment| enrollment.account_id == auth.account_id)
                    .cloned()
                {
                    return Ok((enrollment, false));
                }

                let state_db = self
                    .state_db
                    .as_deref()
                    .ok_or_else(pairing_unavailable_error)?;
                if let Some(mut enrollment) = load_persisted_remote_control_enrollment(
                    Some(state_db),
                    &remote_control_target,
                    &auth.account_id,
                    app_server_client_name,
                )
                .await?
                {
                    enrollment.server_name = server_name.to_string();
                    return Ok((enrollment, false));
                }
            }
            RemoteControlEnrollmentSelection::ReplaceExisting => {}
        }

        let enrollment = enroll_pairing_server(
            http_clients,
            &self.auth_manager,
            auth,
            &remote_control_target,
            installation_id,
            server_name,
        )
        .await?;
        Ok((enrollment, true))
    }

    fn pairing_persistence_key(
        &self,
        app_server_client_name: Option<&str>,
    ) -> io::Result<Option<String>> {
        let mut selected = None;
        self.pairing_persistence_key.send_if_modified(|key| {
            if self.pairing_persistence_key_required && key.is_none()
                && let Some(name) = app_server_client_name
            {
                *key = Some(name.to_string());
                selected = key.clone();
                return true;
            }
            selected = key.clone();
            false
        });
        if self.pairing_persistence_key_required && selected.is_none() {
            return Err(pairing_unavailable_error());
        }
        Ok(selected)
    }

    pub async fn pairing_status(
        &self,
        params: RemoteControlPairingStatusParams,
    ) -> io::Result<RemoteControlPairingStatusResponse> {
        self.run_with_policy(async {
            self.ensure_remote_control_allowed_io()?;
            if !self.desired_state_tx.borrow().is_enabled() {
                return Err(Self::pairing_disabled_error());
            }
            self.pairing_status_with_source(
                RemoteControlHttpClientSource::Pool(&self.http_clients, &self.current_enrollment),
                params,
            )
            .await
        })
        .await
    }

    async fn pairing_status_with_source(
        &self,
        http_clients: RemoteControlHttpClientSource<'_>,
        params: RemoteControlPairingStatusParams,
    ) -> io::Result<RemoteControlPairingStatusResponse> {
        let lifecycle = self.current_enrollment.lifecycle();
        self.run_with_lifecycle(&lifecycle, self.pairing_status_inner(http_clients, params)).await
    }

    async fn pairing_status_inner(
        &self,
        http_clients: RemoteControlHttpClientSource<'_>,
        params: RemoteControlPairingStatusParams,
    ) -> io::Result<RemoteControlPairingStatusResponse> {
        let status_code = remote_control_pairing_status_code(&params)?;
        let mut auth = load_remote_control_auth(&self.auth_manager).await?;
        let app_server_client_name = self.pairing_persistence_key.borrow().clone();
        let app_server_client_name = app_server_client_name.as_deref();
        let mut current_enrollment = self.current_enrollment.lock().await;
        let mut enrollment = current_enrollment
            .as_ref()
            .filter(|enrollment| enrollment.account_id == auth.account_id)
            .cloned()
            .ok_or_else(pairing_unavailable_error)?;
        let status = self.status();
        let installation_id = status.installation_id;
        let server_name = status.server_name;
        if enrollment.should_refresh_server_token()
            && self
                .refresh_or_replace_pairing_enrollment(
                    http_clients,
                    &mut current_enrollment,
                    &mut auth,
                    &installation_id,
                    &server_name,
                    app_server_client_name,
                    &mut enrollment,
                )
                .await?
        {
            return Err(pairing_unavailable_error());
        }
        let pairing_status_request =
            || protocol::RemoteControlPairingStatusRequest::from(status_code.clone());
        drop(current_enrollment);
        let response = pairing_status_request_with_source(
            http_clients,
            &enrollment,
            pairing_status_request(),
        )
        .await;
        let response = match response {
            Err(err) if enroll::pairing_error_requires_server_token_refresh(&err) => {
                let (mut current_enrollment, current, token_changed) =
                    self.pairing_response_enrollment(&enrollment).await?;
                enrollment = current;
                if !token_changed && enroll::pairing_error_rejected_server_token(&err) {
                    clear_pairing_server_token(&mut current_enrollment, &mut enrollment)?;
                }
                if enrollment.should_refresh_server_token()
                    && self
                        .refresh_or_replace_pairing_enrollment(
                            http_clients,
                            &mut current_enrollment,
                            &mut auth,
                            &installation_id,
                            &server_name,
                            app_server_client_name,
                            &mut enrollment,
                        )
                        .await?
                {
                    // The status code belongs to the previous enrollment.
                    return Err(pairing_unavailable_error());
                }
                drop(current_enrollment);
                pairing_status_request_with_source(
                    http_clients,
                    &enrollment,
                    pairing_status_request(),
                )
                .await
            }
            response => response,
        };
        if let Err(err) = &response {
            if enroll::is_missing_remote_app_server(err) {
                let (mut current_enrollment, _, token_changed) =
                    self.pairing_response_enrollment(&enrollment).await?;
                if !token_changed {
                    self.load_or_enroll_pairing_server(
                        http_clients,
                        &mut current_enrollment,
                        &mut auth,
                        &installation_id,
                        &server_name,
                        app_server_client_name,
                        RemoteControlEnrollmentSelection::ReplaceExisting,
                    )
                    .await?;
                }
                return Err(pairing_unavailable_error());
            }
            if err.kind() == io::ErrorKind::PermissionDenied {
                if enroll::pairing_error_rejected_server_token(err) {
                    let (mut current_enrollment, mut current, token_changed) =
                        self.pairing_response_enrollment(&enrollment).await?;
                    if !token_changed {
                        clear_pairing_server_token(&mut current_enrollment, &mut current)?;
                    }
                }
                return Err(pairing_unavailable_error());
            }
        }
        self.validate_pairing_response(&enrollment).await?;
        response
    }

    async fn validate_pairing_response(&self, expected: &RemoteControlEnrollment) -> io::Result<()> {
        let current_auth = load_remote_control_auth(&self.auth_manager).await?;
        if current_auth.account_id != expected.account_id {
            return Err(pairing_unavailable_error());
        }
        if !self.desired_state_tx.borrow().is_enabled() {
            return Err(Self::pairing_disabled_error());
        }

        // No I/O follows this check. A refresh in progress cannot delay a response
        // for the still-committed server; a committed replacement invalidates it.
        let committed = self
            .current_enrollment
            .enrollment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !committed
            .as_ref()
            .is_some_and(|current| same_remote_control_enrollment(current, expected))
        {
            return Err(pairing_unavailable_error());
        }
        Ok(())
    }

    async fn pairing_response_enrollment(
        &self,
        expected: &RemoteControlEnrollment,
    ) -> io::Result<(RemoteControlEnrollmentLease<'_>, RemoteControlEnrollment, bool)> {
        let lease = self.current_enrollment.lock().await;
        let current = lease.as_ref()
            .filter(|current| same_remote_control_enrollment(current, expected))
            .ok_or_else(pairing_unavailable_error)?;
        let token_changed = current.remote_control_token != expected.remote_control_token
            || current.expires_at != expected.expires_at;
        let enrollment = current.clone();
        Ok((lease, enrollment, token_changed))
    }

    pub async fn list_clients(
        &self,
        params: RemoteControlClientsListParams,
    ) -> io::Result<RemoteControlClientsListResponse> {
        self.run_with_policy(async {
            self.ensure_remote_control_allowed_io()?;
            clients::list_remote_control_clients_with_pool(
                &self.http_clients,
                &self.current_enrollment,
                &self.remote_control_url,
                &self.auth_manager,
                params,
            )
            .await
        })
        .await
    }

    pub async fn revoke_client(
        &self,
        params: RemoteControlClientsRevokeParams,
    ) -> io::Result<RemoteControlClientsRevokeResponse> {
        self.run_with_policy(async {
            self.ensure_remote_control_allowed_io()?;
            clients::revoke_remote_control_client_with_pool(
                &self.http_clients,
                &self.current_enrollment,
                &self.remote_control_url,
                &self.auth_manager,
                params,
            )
            .await
        })
        .await
    }

    fn pairing_disabled_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "remote control pairing requires remote control to be enabled",
        )
    }

    fn publish_status(
        &self,
        connection_status: RemoteControlConnectionStatus,
    ) -> RemoteControlStatusChangedNotification {
        let mut status_change = None;
        self.status_tx.send_if_modified(|status| {
            let next_status =
                remote_control_status_with_connection_status(status, connection_status);
            if *status == next_status {
                return false;
            }

            status_change = Some((status.clone(), next_status.clone()));
            *status = next_status;
            true
        });
        if let Some((previous_status, next_status)) = status_change {
            info!(
                previous_status = ?previous_status.status,
                next_status = ?next_status.status,
                previous_environment_id = ?previous_status.environment_id,
                next_environment_id = ?next_status.environment_id,
                installation_id = %next_status.installation_id,
                server_name = %next_status.server_name,
                "remote control handle status changed"
            );
        }
        self.status()
    }
}

async fn enroll_pairing_server(
    http_clients: RemoteControlHttpClientSource<'_>,
    auth_manager: &Arc<AuthManager>,
    auth: &mut auth::RemoteControlConnectionAuth,
    remote_control_target: &protocol::RemoteControlTarget,
    installation_id: &str,
    server_name: &str,
) -> io::Result<RemoteControlEnrollment> {
    let client = http_clients
        .client_for_url(&remote_control_target.enroll_url)
        .await?;
    let mut auth_recovery = auth_manager.unauthorized_recovery();
    let mut auth_change_rx = auth_manager.auth_change_receiver();
    for attempt in 0..auth::REMOTE_CONTROL_AUTH_ATTEMPTS {
        match enroll_remote_control_server_with_client(
            &client,
            http_clients.request_state(),
            remote_control_target,
            auth,
            installation_id,
            server_name,
        )
        .await
        {
            Ok(enrollment) => return Ok(enrollment),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                if attempt + 1 == auth::REMOTE_CONTROL_AUTH_ATTEMPTS
                    || !recover_remote_control_auth(&mut auth_recovery, &mut auth_change_rx, auth).await
                {
                    return Err(err);
                }
                *auth = load_remote_control_auth(auth_manager).await?;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("bounded auth attempts always return the last result")
}

fn remote_control_pairing_status_code(
    params: &RemoteControlPairingStatusParams,
) -> io::Result<RemoteControlPairingStatusCode> {
    match (&params.pairing_code, &params.manual_pairing_code) {
        (Some(pairing_code), None) => Ok(RemoteControlPairingStatusCode::PairingCode(
            pairing_code.clone(),
        )),
        (None, Some(manual_pairing_code)) => Ok(RemoteControlPairingStatusCode::ManualPairingCode(
            manual_pairing_code.clone(),
        )),
        (Some(_), Some(_)) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "remote control pairing status accepts either pairingCode or manualPairingCode, not both",
        )),
        (None, None) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "remote control pairing status requires pairingCode or manualPairingCode",
        )),
    }
}

async fn refresh_pairing_enrollment(
    http_clients: RemoteControlHttpClientSource<'_>,
    current_enrollment: &mut Option<RemoteControlEnrollment>,
    auth_manager: &Arc<AuthManager>,
    auth: &mut auth::RemoteControlConnectionAuth,
    installation_id: &str,
    enrollment: &mut RemoteControlEnrollment,
) -> io::Result<()> {
    let client = http_clients
        .client_for_url(&enrollment.remote_control_target.refresh_url)
        .await?;
    let mut refresh_result = refresh_remote_control_server_with_client(
        &client,
        http_clients.request_state(),
        auth,
        installation_id,
        enrollment,
    )
    .await;
    let mut auth_recovery = auth_manager.unauthorized_recovery();
    let mut auth_change_rx = auth_manager.auth_change_receiver();
    for _ in 1..auth::REMOTE_CONTROL_AUTH_ATTEMPTS {
        if !refresh_result
            .as_ref()
            .is_err_and(|err| err.kind() == io::ErrorKind::PermissionDenied)
        {
            break;
        }
        if recover_remote_control_auth(&mut auth_recovery, &mut auth_change_rx, auth).await {
            match load_remote_control_auth(auth_manager).await {
                Ok(recovered_auth) if recovered_auth.account_id == enrollment.account_id => {
                    *auth = recovered_auth;
                    refresh_result = refresh_remote_control_server_with_client(
                        &client,
                        http_clients.request_state(),
                        auth,
                        installation_id,
                        enrollment,
                    )
                    .await;
                }
                Ok(_) => {
                    enrollment.clear_server_token();
                    refresh_result = Err(pairing_unavailable_error());
                    break;
                }
                Err(err) => {
                    if err.kind() != io::ErrorKind::WouldBlock {
                        enrollment.clear_server_token();
                    }
                    refresh_result = Err(err);
                    break;
                }
            }
        } else {
            enrollment.clear_server_token();
            break;
        }
    }
    if refresh_result
        .as_ref()
        .is_err_and(|err| err.kind() == io::ErrorKind::PermissionDenied)
    {
        enrollment.clear_server_token();
    }
    if !replace_current_enrollment(current_enrollment, enrollment) {
        Err(pairing_unavailable_error())
    } else {
        refresh_result
    }
}

async fn start_pairing_request(
    http_clients: RemoteControlHttpClientSource<'_>,
    enrollment: &RemoteControlEnrollment,
    request: protocol::StartRemoteControlPairingRequest,
) -> io::Result<RemoteControlPairingStartResponse> {
    let client = http_clients
        .client_for_url(&enrollment.remote_control_target.pair_url)
        .await?;
    enrollment
        .start_pairing_with_client(&client, http_clients.request_state(), request)
        .await
}

async fn pairing_status_request_with_source(
    http_clients: RemoteControlHttpClientSource<'_>,
    enrollment: &RemoteControlEnrollment,
    request: protocol::RemoteControlPairingStatusRequest,
) -> io::Result<RemoteControlPairingStatusResponse> {
    let client = http_clients
        .client_for_url(&enrollment.remote_control_target.pair_status_url)
        .await?;
    enrollment
        .pairing_status_with_client(&client, http_clients.request_state(), request)
        .await
}

fn clear_pairing_server_token(
    current_enrollment: &mut Option<RemoteControlEnrollment>,
    enrollment: &mut RemoteControlEnrollment,
) -> io::Result<()> {
    enrollment.clear_server_token();
    if replace_current_enrollment(current_enrollment, enrollment) {
        Ok(())
    } else {
        Err(pairing_unavailable_error())
    }
}

fn pairing_unavailable_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "remote control pairing is unavailable until enrollment completes",
    )
}

fn remote_control_status_with_connection_status(
    status: &RemoteControlStatusChangedNotification,
    connection_status: RemoteControlConnectionStatus,
) -> RemoteControlStatusChangedNotification {
    RemoteControlStatusChangedNotification {
        status: connection_status,
        server_name: status.server_name.clone(),
        installation_id: status.installation_id.clone(),
        environment_id: if connection_status == RemoteControlConnectionStatus::Disabled {
            None
        } else {
            status.environment_id.clone()
        },
    }
}

fn publish_current_enrollment(
    current_enrollment: &mut Option<RemoteControlEnrollment>,
    enrollment: &RemoteControlEnrollment,
) {
    *current_enrollment = Some(enrollment.clone());
}

fn replace_current_enrollment(
    current_enrollment: &mut Option<RemoteControlEnrollment>,
    enrollment: &RemoteControlEnrollment,
) -> bool {
    if !current_enrollment
        .as_ref()
        .is_some_and(|current| same_remote_control_enrollment(current, enrollment))
    {
        return false;
    }
    *current_enrollment = Some(enrollment.clone());
    true
}

fn same_remote_control_enrollment(
    left: &RemoteControlEnrollment,
    right: &RemoteControlEnrollment,
) -> bool {
    // A refresh rotates only the bearer. Pairing remains current while the same persisted server
    // record is still selected for the current account.
    left.account_id == right.account_id
        && left.remote_control_target == right.remote_control_target
        && left.server_id == right.server_id
        && left.environment_id == right.environment_id
}

struct RemoteControlWorkerExit {
    stopped: CancellationToken,
    shutdown: CancellationToken,
    status: watch::Sender<RemoteControlStatusChangedNotification>,
}

impl Drop for RemoteControlWorkerExit {
    fn drop(&mut self) {
        self.stopped.cancel();
        if !self.shutdown.is_cancelled() {
            self.status.send_if_modified(|status| {
                if status.status == RemoteControlConnectionStatus::Disabled {
                    return false;
                }
                status.status = RemoteControlConnectionStatus::Errored;
                status.environment_id = None;
                true
            });
        }
    }
}

pub async fn start_remote_control(
    config: RemoteControlStartConfig,
    state_db: Option<Arc<StateRuntime>>,
    auth_manager: Arc<AuthManager>,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
    app_server_client_name_rx: Option<oneshot::Receiver<String>>,
    startup_mode: RemoteControlStartupMode,
) -> io::Result<(JoinHandle<()>, RemoteControlHandle)> {
    let http_clients = remote_control_http_clients(config.http_client_factory.clone());
    let policy = config.policy;
    let policy_epoch = (policy != RemoteControlPolicy::Unresolved)
        .then(|| auth_manager.policy_auth_snapshot().ok().map(|(epoch, _)| epoch))
        .flatten();
    let (shared_policy, websocket_policy) = watch::channel((policy, policy_epoch));
    let shared_policy = Arc::new(shared_policy);
    let mut policy_auth_changes = auth_manager.auth_change_receiver();
    let state_db_available = state_db.is_some();
    let requested_initial_enabled = startup_mode == RemoteControlStartupMode::EnabledEphemeral;
    if codex_protocol::timing::observations::enabled() {
        use codex_protocol::timing::process_monotonic_ns;
        let build = codex_utils_build_info::BuildInfo::current();
        let monotonic_before_ns = u64::try_from(process_monotonic_ns()).ok();
        let unix_ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .ok().and_then(|duration| u64::try_from(duration.as_nanos()).ok());
        let monotonic_after_ns = u64::try_from(process_monotonic_ns()).ok();
        let _ = codex_protocol::timing::observations::record(
            "mobile_backend_epoch", "", "", "",
            serde_json::json!({
                "unix_ns": unix_ns, "monotonic_before_ns": monotonic_before_ns,
                "monotonic_after_ns": monotonic_after_ns,
                "build_version": build.version, "build_commit": build.commit,
                "build_dirty": build.dirty, "build_profile": build.profile,
                "startup_mode": format!("{startup_mode:?}"), "startup_policy": format!("{policy:?}"),
                "state_db_available": state_db_available,
            }),
        );
    }
    let desired_state = match (state_db_available, policy, startup_mode) {
        (false, _, _) | (_, _, RemoteControlStartupMode::DisabledEphemeral)
        | (_, RemoteControlPolicy::DisabledByRequirements, _) => RemoteControlDesiredState::Disabled,
        (_, RemoteControlPolicy::Unresolved, mode) => RemoteControlDesiredState::DeferredStartup(mode),
        (_, RemoteControlPolicy::Allowed, mode) => RemoteControlDesiredState::from_startup_mode(mode),
    };
    let initial_enabled = desired_state.is_enabled();
    if requested_initial_enabled && !state_db_available {
        warn!("remote control disabled because sqlite state db is unavailable");
    }
    let remote_control_target = if initial_enabled {
        Some(normalize_remote_control_url(&config.remote_control_url)?)
    } else {
        None
    };

    let (desired_state_tx, _desired_state_rx) = watch::channel(desired_state);
    let desired_state_tx = Arc::new(desired_state_tx);
    let desired_state_rpc_lock = Arc::new(Semaphore::new(1));
    let desired_state_persistence_lock = Arc::new(Semaphore::new(1));
    let websocket_desired_state_tx = desired_state_tx.clone();
    let websocket_desired_state_persistence_lock = desired_state_persistence_lock.clone();
    let current_enrollment = Arc::new(RemoteControlEnrollmentState::new(
        None,
        shared_policy.subscribe(),
        auth_manager.clone(),
        shutdown_token.clone(),
    ));
    let websocket_current_enrollment = current_enrollment.clone();
    let persistence_owner = current_enrollment.clone();
    let pairing_persistence_key_required = app_server_client_name_rx.is_some();
    let (pairing_persistence_key, _pairing_persistence_key_rx) = watch::channel(None);
    let websocket_pairing_persistence_key = pairing_persistence_key.clone();
    let handle_auth_manager = auth_manager.clone();
    let handle_state_db = state_db.clone();
    let server_name = gethostname().to_string_lossy().trim().to_string();
    let remote_control_url = config.remote_control_url;
    let installation_id = config.installation_id;
    let initial_status = RemoteControlStatusChangedNotification {
        status: if initial_enabled {
            RemoteControlConnectionStatus::Connecting
        } else {
            RemoteControlConnectionStatus::Disabled
        },
        server_name: server_name.clone(),
        installation_id: installation_id.clone(),
        environment_id: None,
    };
    let (status_tx, _status_rx) = watch::channel(initial_status);
    let status_publisher = RemoteControlStatusPublisher::new(status_tx.clone());
    let remote_control_url_for_log = diagnostic_remote_control_url(&remote_control_url);
    info!(
        remote_control_url = %remote_control_url_for_log,
        installation_id = %installation_id,
        server_name = %server_name,
        state_db_available,
        ?desired_state,
        "starting app-server remote control websocket task"
    );
    let handle_remote_control_url = remote_control_url.clone();
    let installation_id_for_log = installation_id.clone();
    let server_name_for_log = server_name.clone();
    let shutdown_token_for_log = shutdown_token.clone();
    let websocket_http_clients = http_clients.clone();
    let worker_stopped = CancellationToken::new();
    let worker_exit = RemoteControlWorkerExit {
        stopped: worker_stopped.clone(),
        shutdown: shutdown_token.clone(),
        status: status_tx.clone(),
    };
    let handle = RemoteControlHandle {
        policy: shared_policy,
        worker_stopped,
        desired_state_tx,
        desired_state_rpc_lock,
        desired_state_persistence_lock,
        status_tx: Arc::new(status_tx),
        state_db: handle_state_db,
        remote_control_url: handle_remote_control_url,
        current_enrollment,
        pairing_persistence_key,
        pairing_persistence_key_required,
        auth_manager: handle_auth_manager,
        http_clients,
    };
    let monitor = handle.clone();
    let join_handle = tokio::spawn(async move {
        info!(
            remote_control_url = %remote_control_url_for_log,
            installation_id = %installation_id_for_log,
            server_name = %server_name_for_log,
            ?desired_state,
            "app-server remote control websocket task started"
        );
        let websocket_task = RemoteControlWebsocket::new(
            websocket::RemoteControlWebsocketConfig {
                remote_control_url,
                installation_id,
                remote_control_target,
                server_name,
                http_clients: websocket_http_clients,
            },
            state_db,
            auth_manager,
            RemoteControlChannels {
                transport_event_tx,
                status_publisher,
                current_enrollment: websocket_current_enrollment,
                pairing_persistence_key: websocket_pairing_persistence_key,
                desired_state_persistence_lock: websocket_desired_state_persistence_lock,
                policy_rx: websocket_policy,
            },
            shutdown_token,
            websocket_desired_state_tx,
        )
        .run(app_server_client_name_rx);
        let websocket_task = AssertUnwindSafe(websocket_task).catch_unwind();
        tokio::pin!(websocket_task);
        let outcome = loop {
            tokio::select! {
                biased;
                changed = policy_auth_changes.changed() => {
                    if changed.is_ok() {
                        // A completed account id keeps its identity's decision, held for a
                        // requirements re-check. Any other identity change disables remote
                        // control until a decision for the new identity is recorded.
                        // Use the same auth -> lifecycle -> policy ordering as enable.
                        // A watch can coalesce disable and re-enable during backoff.
                        let disable_if_changed = |identity: Option<PolicyIdentity>| {
                            let _ = monitor.current_enrollment.retire_lifecycle_if(
                                || {
                                    !identity.is_some_and(|identity| {
                                        policy_decided_for_identity(*monitor.policy.borrow(), identity)
                                    }) && !matches!(
                                        *monitor.desired_state_tx.borrow(),
                                        RemoteControlDesiredState::DeferredStartup(_) | RemoteControlDesiredState::Disabled
                                    )
                                },
                                || monitor.publish_disabled(),
                            );
                        };
                        if monitor.auth_manager.with_policy_identity(|identity| {
                            disable_if_changed(Some(identity));
                        }).is_err() {
                            disable_if_changed(None);
                        }
                    }
                }
                outcome = &mut websocket_task => break outcome,
            }
        };
        drop(worker_exit);
        persistence_owner.drain_persistence().await;
        match outcome {
            Ok(()) => {
                let shutdown_requested = shutdown_token_for_log.is_cancelled();
                if shutdown_requested {
                    info!(
                        remote_control_url = %remote_control_url_for_log,
                        installation_id = %installation_id_for_log,
                        server_name = %server_name_for_log,
                        shutdown_requested,
                        "app-server remote control websocket task exited"
                    );
                } else {
                    warn!(
                        remote_control_url = %remote_control_url_for_log,
                        installation_id = %installation_id_for_log,
                        server_name = %server_name_for_log,
                        shutdown_requested,
                        "app-server remote control websocket task exited without shutdown"
                    );
                }
            }
            Err(panic) => {
                error!(
                    remote_control_url = %remote_control_url_for_log,
                    installation_id = %installation_id_for_log,
                    server_name = %server_name_for_log,
                    "app-server remote control websocket task panicked"
                );
                std::panic::resume_unwind(panic);
            }
        }
    });

    Ok((join_handle, handle))
}

