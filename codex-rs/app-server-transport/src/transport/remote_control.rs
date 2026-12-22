mod auth;
mod client_tracker;
mod clients;
mod delivery_observation;
mod desired_state;
mod enroll;
mod enrollment_state;
mod pairing;
mod preview;
pub use preview::REMOTE_PREVIEW_FIELD_BYTES;
pub use preview::preview_remote_notification;
mod protocol;
mod segment;
pub use segment::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES;
mod server_api;
mod startup;
mod websocket;

use self::auth::load_remote_control_auth;
use self::desired_state::RemoteControlDesiredState;
use self::desired_state::acquire_persistence_lock;
use self::enrollment_state::RemoteControlEnrollmentLease;
use self::enrollment_state::RemoteControlEnrollmentState;
use self::enrollment_state::RemoteControlLifecycle;
use self::enrollment_state::RemoteControlServiceDeferred;
use self::enrollment_state::publish_current_enrollment;
use self::enrollment_state::same_remote_control_enrollment;
use self::pairing::RemoteControlHttpClientSource;

pub use self::protocol::ClientId;
pub use self::protocol::remote_control_user_agent;
pub use self::segment::remote_control_response_size_error;
pub use self::enrollment_state::remote_control_retry_details;
pub use self::startup::start_remote_control;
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
use codex_app_server_protocol_types::RemoteControlStatusChangedNotification;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use codex_login::auth::PolicyIdentity;
use codex_state::StateRuntime;
use std::error::Error;
use std::fmt;
use std::io;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;

const LOG_TARGET: &str = module_path!();

pub use delivery_observation::observe_remote_response;
pub use delivery_observation::rpc_request_key_v1;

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

// Pairing and websocket connect share one selected server so they cannot enroll or replace
// different persisted rows while either path is awaiting backend I/O.
type CurrentRemoteControlEnrollment = Arc<RemoteControlEnrollmentState>;
type RemoteControlPairingPersistenceKey = watch::Sender<Option<String>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoteControlEnrollmentSelection {
    ReuseOrCreate,
    ReplaceExisting,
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

    fn publish_status(
        &self,
        connection_status: RemoteControlConnectionStatus,
    ) -> RemoteControlStatusChangedNotification {
        let status_change = publish_status_change(&self.status_tx, |status| {
            Some(remote_control_status_with_connection_status(status, connection_status))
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

/// Decide under the watch lock, then log the exact transition outside it.
/// Lifecycle/selection guards must run inside `next`, not before publication.
fn publish_status_change(
    tx: &watch::Sender<RemoteControlStatusChangedNotification>,
    next: impl FnOnce(&RemoteControlStatusChangedNotification) -> Option<RemoteControlStatusChangedNotification>,
) -> Option<(RemoteControlStatusChangedNotification, RemoteControlStatusChangedNotification)> {
    let mut change = None;
    tx.send_if_modified(|status| {
        let Some(next) = next(status) else {
            return false;
        };
        if *status == next {
            return false;
        }
        let previous = std::mem::replace(status, next);
        change = Some((previous, status.clone()));
        true
    });
    change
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
