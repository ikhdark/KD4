use super::RemoteControlEnableError;
use super::RemoteControlHandle;
use super::RemoteControlStartupMode;
use super::RemoteControlLifecycle;
use super::enroll::persist_remote_control_enrollment;
use super::protocol::normalize_remote_control_url;
use super::publish_current_enrollment;
use super::websocket::RemoteControlStatusPublisher;
use codex_app_server_protocol_types::RemoteControlStatusChangedNotification;
use codex_state::RemoteControlEnrollmentRecord;
use std::io;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteControlDesiredState {
    // No backend admission until managed requirements allow this startup intent.
    DeferredStartup(RemoteControlStartupMode),
    // `Unknown` exists only on plain startup, and after an identity change of a durably enabled
    // session, before auth and enrollment scope resolve. Persisted
    // `1` is `Enabled { persistence_preference: Some(true) }`; `0`, `NULL`, or no row are
    // `NotSaved`. The `--remote-control` start is `Enabled { persistence_preference: None }`, so new rows
    // keep `NULL`; durable RPC enable uses `Some(true)`, so new rows get `1`. Durable disable writes
    // `0` before returning success. `Disabled` carries no
    // preference because disabled sessions do not create enrollments.
    Unknown,
    /// Off because the current account saved no consent. Another account, whose
    /// own saved choice is then looked up, may have one. `Disabled` is final.
    NotSaved,
    Disabled,
    Enabled {
        persistence_preference: Option<bool>,
    },
}
impl RemoteControlDesiredState {
    pub(super) fn from_startup_mode(mode: RemoteControlStartupMode) -> Self {
        match mode {
            RemoteControlStartupMode::ResolvePersisted => Self::Unknown,
            RemoteControlStartupMode::DisabledEphemeral => Self::Disabled,
            RemoteControlStartupMode::EnabledEphemeral => Self::Enabled {
                persistence_preference: None,
            },
        }
    }

    pub(super) fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled { .. })
    }
}

pub(super) async fn acquire_persistence_lock(lock: &Arc<Semaphore>) -> OwnedSemaphorePermit {
    lock.clone()
        .acquire_owned()
        .await
        .unwrap_or_else(|_| unreachable!())
}

pub(super) fn desired_state_from_persisted_enrollment(
    enrollment: Option<&RemoteControlEnrollmentRecord>,
) -> RemoteControlDesiredState {
    if enrollment.and_then(|enrollment| enrollment.remote_control_enabled) == Some(true) {
        RemoteControlDesiredState::Enabled {
            persistence_preference: Some(true),
        }
    } else {
        RemoteControlDesiredState::NotSaved
    }
}

impl RemoteControlHandle {
    pub async fn resolve_persisted_preference(&self) -> io::Result<bool> {
        if self.ensure_remote_control_allowed().is_err() {
            return Ok(false);
        }
        let _transition = self
            .desired_state_rpc_lock
            .acquire()
            .await
            .unwrap_or_else(|_| unreachable!());
        if !matches!(
            *self.desired_state_tx.borrow(),
            RemoteControlDesiredState::Unknown
        ) {
            return Ok(self.desired_state_tx.borrow().is_enabled());
        }

        let auth = super::auth::load_remote_control_auth(&self.auth_manager).await?;
        let remote_control_target = normalize_remote_control_url(&self.remote_control_url)?;
        let app_server_client_name =
            self.pairing_persistence_key(/*app_server_client_name*/ None)?;
        let mut current_enrollment = self.current_enrollment.lock().await;
        let enrollment = self
            .state_db
            .get_remote_control_enrollment(
                &remote_control_target.websocket_url,
                &auth.account_id,
                app_server_client_name.as_deref(),
            )
            .await
            .map_err(io::Error::other)?;
        let desired_state = desired_state_from_persisted_enrollment(enrollment.as_ref());
        if desired_state.is_enabled()
            && matches!(
                *self.desired_state_tx.borrow(),
                RemoteControlDesiredState::Unknown
            )
        {
            *current_enrollment = enrollment.map(|record| {
                super::enroll::RemoteControlEnrollment::from_persisted(
                    &remote_control_target,
                    record,
                )
            });
        }
        // Publish the account scope before making its durable preference usable by connect.
        drop(current_enrollment);
        self.desired_state_tx.send_if_modified(|state| {
            if !matches!(*state, RemoteControlDesiredState::Unknown) {
                return false;
            }
            *state = desired_state;
            true
        });
        Ok(self.desired_state_tx.borrow().is_enabled())
    }

    pub async fn enable(
        &self,
        app_server_client_name: Option<&str>,
    ) -> io::Result<RemoteControlStatusChangedNotification> {
        // Capture the generation before waiting on the gate. If disable already
        // published a fresh generation, its persistence is ahead of us in that gate.
        let lifecycle = self.current_enrollment.lifecycle();
        self.retry_transient(Some(&lifecycle), || self.enable_once(&lifecycle, app_server_client_name))
            .await
    }

    async fn enable_once(
        &self,
        lifecycle: &Arc<RemoteControlLifecycle>,
        app_server_client_name: Option<&str>,
    ) -> io::Result<RemoteControlStatusChangedNotification> {
        self.run_with_policy(async {
            self.ensure_remote_control_allowed()
                .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err))?;
            let transition = self.run_with_lifecycle(lifecycle, async {
                Ok(self.desired_state_rpc_lock.clone().acquire_owned().await.unwrap_or_else(|_| unreachable!()))
            }).await?;
            let mut auth = super::auth::load_remote_control_auth(&self.auth_manager).await?;
            let remote_control_target = normalize_remote_control_url(&self.remote_control_url)?;
            let app_server_client_name = self.pairing_persistence_key(app_server_client_name)?;
            let app_server_client_name = app_server_client_name.as_deref();
            let status = self.status();
            let mut current_enrollment = self.run_with_lifecycle(lifecycle, async {
                Ok(self.current_enrollment.lock().await)
            }).await?;
            let (enrollment, _) = self.run_with_lifecycle(lifecycle, self
                .load_or_enroll_server(
                    &current_enrollment,
                    &mut auth,
                    &status.installation_id,
                    &status.server_name,
                    app_server_client_name,
                    super::RemoteControlEnrollmentSelection::ReuseOrCreate,
                ))
                .await?;

            let current_auth = super::auth::load_remote_control_auth(&self.auth_manager).await?;
            if current_auth.account_id != auth.account_id {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "remote control account changed during enrollment",
                ));
            }

            let persistence = acquire_persistence_lock(&self.desired_state_persistence_lock).await;
            let write_db = self.state_db.clone();
            let websocket_url = remote_control_target.websocket_url.clone();
            let account_id = auth.account_id.clone();
            let client_name = app_server_client_name.map(str::to_string);
            let ((transition, persistence, _), updated) = self
                .current_enrollment
                .run_persistence(
                    Some(lifecycle),
                    (transition, persistence, current_enrollment.permit.clone()),
                    async move {
                        write_db
                            .set_remote_control_enabled(
                                &websocket_url,
                                &account_id,
                                client_name.as_deref(),
                                /*remote_control_enabled*/ true,
                            )
                            .await
                            .map_err(io::Error::other)
                    },
                )
                .await?;
            // Do not start an INSERT from the background if the caller was retired
            // while the UPDATE was outstanding. Transfer custody again if needed.
            let _guards = if updated == 0 {
                persist_remote_control_enrollment(
                    &current_enrollment,
                    &self.state_db,
                    &remote_control_target,
                    &auth.account_id,
                    app_server_client_name,
                    &enrollment,
                    Some(true),
                    (transition, persistence),
                )
                .await?
            } else {
                (transition, persistence)
            };
            // The RPC and persistence permits still cover local publication.
            // A newer disable writes last even if its intent arrived mid-write.
            // Auth must precede lifecycle, as it does in update_policy. A queued
            // auth writer must never strand a denial reader waiting on our guard.
            self.auth_manager.with_policy_identity(|identity| {
                let _lifecycle_commit = self.current_enrollment.lifecycle.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if lifecycle.is_retired() {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "remote control enable superseded"));
                }
                publish_current_enrollment(&mut current_enrollment, &enrollment);
                self.enable_at_identity(identity).map_err(|err| {
                    let kind = match err {
                        RemoteControlEnableError::Unavailable(_) => io::ErrorKind::NotFound,
                        RemoteControlEnableError::DisabledByRequirements(_) => {
                            io::ErrorKind::PermissionDenied
                        }
                    };
                    io::Error::new(kind, err)
                })?;
                RemoteControlStatusPublisher::new(self.status_tx.as_ref().clone())
                    .publish_environment_id(Some(enrollment.environment_id));
                Ok(self.status())
            }).map_err(|_| io::Error::new(
                io::ErrorKind::PermissionDenied,
                RemoteControlEnableError::DisabledByRequirements(
                    super::RemoteControlDisabledByRequirements,
                ),
            ))?
        })
        .await
    }
}
