use super::CurrentRemoteControlEnrollment;
use super::RemoteControlDisabledByRequirements;
use super::RemoteControlPolicyDecision;
use super::RemoteControlUnavailable;
use super::client_tracker;
use super::enroll;
use super::policy_admits;
use super::policy_admits_current_identity;
use super::server_api;
use super::enroll::RemoteControlEnrollment;
use super::server_api::RemoteControlCooldown;
use super::server_api::RemoteControlDeadline;
use codex_login::AuthManager;
use std::error::Error;
use std::fmt;
use std::io;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub(super) const RETIRED_BY_DISABLE: &str = "remote control operation retired by disable";
pub(super) const POLICY_IDENTITY_CHANGED: &str = "remote control policy identity changed";

pub(super) struct RemoteControlEnrollmentState {
    pub(super) enrollment: StdMutex<Option<RemoteControlEnrollment>>,
    pub(super) selection_changed: watch::Sender<()>,
    /// Wakes a reconnect that is waiting out its backoff. A service cooldown still counts.
    pub(super) enable_requested: tokio::sync::Notify,
    client_activity: StdMutex<Arc<client_tracker::ClientActivity>>,
    lock: Arc<Semaphore>,
    persistence_tasks: StdMutex<TaskTracker>,
    persistence_shutdown: CancellationToken,
    pub(super) lifecycle: StdMutex<Arc<RemoteControlLifecycle>>,
    retry_after: StdMutex<RemoteControlCooldown>,
    request_policy: watch::Receiver<RemoteControlPolicyDecision>,
    request_auth_manager: Arc<AuthManager>,
}

pub(super) struct RemoteControlLifecycle {
    retired: AtomicBool,
    pub(super) retirement_wake: CancellationToken,
}

impl RemoteControlLifecycle {
    fn new() -> Self {
        Self {
            retired: AtomicBool::new(false),
            retirement_wake: CancellationToken::new(),
        }
    }

    pub(super) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }
}

#[derive(Debug)]
pub(super) struct RemoteControlServiceDeferred {
    retry_at: Option<time::OffsetDateTime>,
    diagnostic: Option<String>,
}

impl RemoteControlServiceDeferred {
    pub(super) fn new(retry_at: Option<time::OffsetDateTime>) -> Self {
        Self {
            retry_at,
            diagnostic: None,
        }
    }

    pub(super) fn from_response(retry_at: Option<time::OffsetDateTime>, diagnostic: String) -> io::Error {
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

pub(super) const TRANSIENT_RETRY_STEP: std::time::Duration = std::time::Duration::from_millis(500);

/// Failures that pass without anybody changing anything.
enum TransientFailure {
    PairingCodeExpired,
    Service(Option<time::OffsetDateTime>),
    AuthPending,
}

fn transient_failure(error: &io::Error) -> Option<TransientFailure> {
    if error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<enroll::ExpiredPairingCode>)
    {
        return Some(TransientFailure::PairingCodeExpired);
    }
    error.get_ref()
        .and_then(|cause| cause.downcast_ref::<RemoteControlServiceDeferred>())
        .map(|deferred| deferred.retry_at)
        .or_else(|| server_api::retryable_service_deadline(error))
        .map(TransientFailure::Service)
        .or_else(|| (error.kind() == io::ErrorKind::WouldBlock).then_some(TransientFailure::AuthPending))
}

/// How long to wait before repeating an operation after its `failures`th failure.
pub(super) fn transient_retry_delay(error: &io::Error, failures: u32) -> Option<std::time::Duration> {
    let backoff = TRANSIENT_RETRY_STEP * 2u32.saturating_pow(failures - 1).min(8);
    match transient_failure(error)? {
        // A second expired code in a row means that the clocks disagree.
        TransientFailure::PairingCodeExpired => (failures == 1).then_some(std::time::Duration::ZERO),
        TransientFailure::Service(Some(retry_at)) => Some(
            std::time::Duration::try_from(retry_at - time::OffsetDateTime::now_utc())
                .unwrap_or_default()
                .max(TRANSIENT_RETRY_STEP),
        ),
        TransientFailure::Service(None) | TransientFailure::AuthPending => Some(backoff),
    }
}

/// Stable wire reason and optional RFC3339 deadline; no service body or credential data.
pub fn remote_control_retry_details(error: &io::Error) -> Option<(&'static str, Option<String>)> {
    Some(match transient_failure(error)? {
        TransientFailure::PairingCodeExpired => ("remoteControlPairingCodeExpired", None),
        TransientFailure::Service(deadline) => {
            let retry_at = deadline.and_then(|at| at.format(&time::format_description::well_known::Rfc3339).ok());
            (if retry_at.is_some() { "remoteControlCooldown" } else { "remoteControlServiceUnavailable" }, retry_at)
        }
        TransientFailure::AuthPending => ("remoteControlAuthPending", None),
    })
}
impl RemoteControlEnrollmentState {
    pub(super) fn new(
        request_policy: watch::Receiver<RemoteControlPolicyDecision>,
        request_auth_manager: Arc<AuthManager>,
        persistence_shutdown: CancellationToken,
    ) -> Self {
        Self {
            enrollment: StdMutex::new(None),
            selection_changed: watch::Sender::new(()),
            enable_requested: tokio::sync::Notify::new(),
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

    pub(super) fn retry_after(&self) -> Option<RemoteControlDeadline> {
        self.retry_after
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_deadline()
    }

    pub(super) fn admit_request(&self) -> io::Result<()> {
        // HTTP-client preparation can await after the public operation's first
        // check. Revalidate at the actual shared backend admission boundary.
        if !policy_admits_current_identity(&self.request_policy, &self.request_auth_manager) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "remote control request denied by managed policy"));
        }
        if let Some(deadline) = self.retry_after() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                RemoteControlServiceDeferred::new(deadline.reported_at()),
            ));
        }
        Ok(())
    }

    pub(super) fn record_retry_after(
        &self,
        status: http::StatusCode,
        headers: &http::HeaderMap,
    ) -> Option<time::OffsetDateTime> {
        self.record_retry_after_deadline(status, headers)
            .and_then(RemoteControlDeadline::reported_at)
    }

    // Parse relative advice once at headers so diagnostics cannot move its deadline.
    pub(super) fn record_retry_after_deadline(
        &self,
        status: http::StatusCode,
        headers: &http::HeaderMap,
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

    pub(super) async fn lock(self: &Arc<Self>) -> RemoteControlEnrollmentLease<'_> {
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
                    RETIRED_BY_DISABLE,
                ));
            }
            Ok(identity.current_epoch)
        })?
    }

    pub(super) async fn run_persistence<G, T>(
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
                            POLICY_IDENTITY_CHANGED,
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

    pub(super) async fn drain_persistence(&self) {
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
    pub(super) fn client_activity(&self) -> Arc<client_tracker::ClientActivity> {
        self.client_activity.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub(super) fn snapshot(&self) -> Option<RemoteControlEnrollment> {
        self.enrollment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn if_selected(&self, expected: &RemoteControlEnrollment, publish: impl FnOnce()) -> bool {
        let current = self.enrollment.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !current.as_ref().is_some_and(|current| same_remote_control_enrollment(current, expected)) {
            return false;
        }
        publish();
        true
    }

    pub(super) fn lifecycle(&self) -> Arc<RemoteControlLifecycle> {
        self.lifecycle.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub(super) fn retire_lifecycle_if<T>(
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

pub(super) struct RemoteControlEnrollmentLease<'a> {
    pub(super) state: &'a CurrentRemoteControlEnrollment,
    enrollment: Option<RemoteControlEnrollment>,
    dirty: bool,
    pub(super) lifecycle: Arc<RemoteControlLifecycle>,
    pub(super) permit: Arc<OwnedSemaphorePermit>,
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

pub(super) fn publish_current_enrollment(
    current_enrollment: &mut Option<RemoteControlEnrollment>,
    enrollment: &RemoteControlEnrollment,
) {
    *current_enrollment = Some(enrollment.clone());
}

pub(super) fn replace_current_enrollment(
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

pub(super) fn same_remote_control_enrollment(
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
