use super::RemoteControlEnrollmentAuthContext;
use super::state_repaired_error;
use super::super::LOG_TARGET;
use super::super::RemoteControlAuthContext;
use super::super::RemoteControlConnectOptions;
use super::super::RemoteControlStatusPublisher;
use crate::transport::remote_control::CurrentRemoteControlEnrollment;
use crate::transport::remote_control::RemoteControlEnrollmentLease;
use crate::transport::remote_control::RemoteControlEnrollmentSelection;
use crate::transport::remote_control::desired_state::RemoteControlDesiredState;
use crate::transport::remote_control::desired_state::acquire_persistence_lock;
use crate::transport::remote_control::desired_state::desired_state_from_persisted_enrollment;
use crate::transport::remote_control::diagnostic_remote_control_url;
use crate::transport::remote_control::policy_admits_current_identity;
use crate::transport::remote_control::protocol::RemoteControlTarget;
use crate::transport::remote_control::same_remote_control_enrollment;
use crate::transport::remote_control::auth::RemoteControlConnectionAuth;
use crate::transport::remote_control::auth::load_remote_control_auth;
use crate::transport::remote_control::auth::recover_remote_control_auth;
use crate::transport::remote_control::enroll::RemoteControlEnrollment;
use crate::transport::remote_control::enroll::is_missing_remote_app_server;
use crate::transport::remote_control::enroll::load_persisted_remote_control_enrollment;
use crate::transport::remote_control::enroll::persist_remote_control_enrollment;
use crate::transport::remote_control::server_api::enroll_remote_control_server_with_client;
use crate::transport::remote_control::server_api::needs_account_auth_recovery;
use crate::transport::remote_control::server_api::refresh_remote_control_server_with_client;
use codex_login::AuthManager;
use codex_state::StateRuntime;
use std::io;
use std::io::ErrorKind;
use std::sync::Arc;
use tracing::info;

pub(super) const ENROLLMENT_MISSING: &str =
    "missing remote control enrollment after enrollment step";
const STATE_DB_REQUIRED: &str = "remote control requires sqlite state db";

fn retrying_after_auth_recovery(err: &impl std::fmt::Display) -> String {
    format!("{err}; retrying after auth recovery")
}

pub(super) async fn prepare_remote_control_enrollment(
    remote_control_target: &RemoteControlTarget,
    state_db: Option<&StateRuntime>,
    auth_context: &mut RemoteControlAuthContext<'_>,
    enrollment: &mut RemoteControlEnrollmentLease<'_>,
    connect_options: RemoteControlConnectOptions<'_>,
    status_publisher: &RemoteControlStatusPublisher,
) -> io::Result<RemoteControlConnectionAuth> {
    let Some(state_db) = state_db else {
        **enrollment = None;
        return Err(io::Error::new(
            ErrorKind::NotFound,
            STATE_DB_REQUIRED,
        ));
    };

    let auth = match load_remote_control_auth(auth_context.auth_manager).await {
        Ok(auth) => auth,
        Err(err) => {
            if err.kind() == ErrorKind::PermissionDenied {
                // Preserve account ownership of the durable preference while logged out.
                if let Some(enrollment) = enrollment.as_mut() {
                    enrollment.clear_server_token();
                }
                status_publisher.publish_environment_id(/*environment_id*/ None);
            }
            return Err(err);
        }
    };
    if !policy_admits_current_identity(connect_options.policy, auth_context.auth_manager) {
        // The managed-requirements decision predates this account id (or denies remote
        // control). Contact no backend for the account until a decision for the current policy
        // epoch admits it; the connect loop retries when the decision changes.
        return Err(io::Error::new(
            ErrorKind::WouldBlock,
            "remote control is waiting for managed requirements for the current account",
        ));
    }
    let enrollment_account_id = enrollment.as_ref().map(|enrollment| &enrollment.account_id);
    if enrollment_account_id.is_some_and(|account_id| account_id != &auth.account_id) {
        resolve_desired_state_after_account_change(
            state_db,
            remote_control_target,
            auth_context.auth_manager,
            &auth.account_id,
            connect_options,
        )
        .await?;
        info!(target: LOG_TARGET,
            "clearing in-memory remote control enrollment because account id changed: websocket_url={}, previous_account_id={:?}, current_account_id={:?}",
            diagnostic_remote_control_url(&remote_control_target.websocket_url),
            enrollment
                .as_ref()
                .map(|enrollment| enrollment.account_id.as_str()),
            auth.account_id
        );
        **enrollment = None;
        status_publisher.publish_environment_id(/*environment_id*/ None);
        if !connect_options.desired_state_tx.borrow().is_enabled() {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "remote control disabled after account changed",
            ));
        }
    }
    if let Some(enrollment) = enrollment.as_mut() {
        enrollment.remote_control_target = remote_control_target.clone();
        enrollment.server_name = connect_options.server_name.to_string();
    }

    if let Some(enrollment) = enrollment.as_ref() {
        status_publisher.publish_environment_id(Some(enrollment.environment_id.clone()));
    }

    if enrollment.is_none() {
        let loaded_enrollment = load_persisted_remote_control_enrollment(
            Some(state_db),
            remote_control_target,
            &auth.account_id,
            connect_options.app_server_client_name,
        )
        .await?;
        if let Some(loaded_enrollment) = loaded_enrollment.as_ref() {
            status_publisher.publish_environment_id(Some(loaded_enrollment.environment_id.clone()));
        }
        **enrollment = loaded_enrollment.map(|mut enrollment| {
            enrollment.server_name = connect_options.server_name.to_string();
            enrollment
        });
    }

    enroll_and_persist_remote_control_server(
        remote_control_target,
        state_db,
        RemoteControlEnrollmentAuthContext {
            auth: &auth,
            recovery: auth_context,
        },
        enrollment,
        connect_options,
        status_publisher,
        RemoteControlEnrollmentSelection::ReuseOrCreate,
    )
    .await?;

    if enrollment
        .as_ref()
        .ok_or_else(|| io::Error::other(ENROLLMENT_MISSING))?
        .should_refresh_server_token()
    {
        let enrollment_ref = enrollment.as_ref().ok_or_else(|| {
            io::Error::other(ENROLLMENT_MISSING)
        })?;
        let server_id = enrollment_ref.server_id.clone();
        let environment_id = enrollment_ref.environment_id.clone();

        info!(target: LOG_TARGET,
            "refreshing remote control server token: websocket_url={}, refresh_url={}, account_id={}, server_id={}, environment_id={}",
            diagnostic_remote_control_url(&remote_control_target.websocket_url),
            diagnostic_remote_control_url(&remote_control_target.refresh_url),
            auth.account_id,
            server_id,
            environment_id
        );
        let enrollment_ref = enrollment.as_mut().ok_or_else(|| {
            io::Error::other("missing remote control enrollment before server refresh")
        })?;
        let client = connect_options
            .http_clients
            .client_for_url(&remote_control_target.refresh_url)
            .await
            .map_err(io::Error::other)?;
        match refresh_remote_control_server_with_client(
            &client,
            connect_options.request_state,
            &auth,
            connect_options.installation_id,
            enrollment_ref,
        )
        .await
        {
            Ok(()) => {}
            Err(err) if is_missing_remote_app_server(&err) => {
                info!(target: LOG_TARGET,
                    "remote control server refresh returned HTTP 404; replacing stale enrollment: websocket_url={}, account_id={}, server_id={}, environment_id={}",
                    diagnostic_remote_control_url(&remote_control_target.websocket_url),
                    auth.account_id,
                    server_id,
                    environment_id,
                );
                enroll_and_persist_remote_control_server(
                    remote_control_target,
                    state_db,
                    RemoteControlEnrollmentAuthContext {
                        auth: &auth,
                        recovery: auth_context,
                    },
                    enrollment,
                    connect_options,
                    status_publisher,
                    RemoteControlEnrollmentSelection::ReplaceExisting,
                )
                .await?;
            }
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                if needs_account_auth_recovery(&err)
                    && recover_remote_control_auth(
                        auth_context.auth_recovery,
                        auth_context.auth_change_rx,
                        &auth,
                    )
                    .await
                {
                    return Err(state_repaired_error(retrying_after_auth_recovery(&err)));
                }
                enrollment_ref.clear_server_token();
                return Err(err);
            }
            Err(err) => return Err(err),
        }
    }

    let prepared = enrollment.as_ref().ok_or_else(|| {
        io::Error::other("missing remote control enrollment after credential preparation")
    })?;
    if prepared.should_refresh_server_token() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "remote control server credential expired during preparation",
        ));
    }
    Ok(auth)
}

async fn resolve_desired_state_after_account_change(
    state_db: &StateRuntime,
    remote_control_target: &RemoteControlTarget,
    auth_manager: &Arc<AuthManager>,
    account_id: &str,
    connect_options: RemoteControlConnectOptions<'_>,
) -> io::Result<()> {
    let durable_enabled = RemoteControlDesiredState::Enabled {
        persistence_preference: Some(true),
    };
    if *connect_options.desired_state_tx.borrow() != durable_enabled {
        return Ok(());
    }

    let _persistence =
        acquire_persistence_lock(connect_options.desired_state_persistence_lock).await;
    if *connect_options.desired_state_tx.borrow() != durable_enabled {
        return Ok(());
    }
    let enrollment = state_db
        .get_remote_control_enrollment(
            &remote_control_target.websocket_url,
            account_id,
            connect_options.app_server_client_name,
        )
        .await
        .map_err(io::Error::other)?;
    let current_auth = load_remote_control_auth(auth_manager).await?;
    if current_auth.account_id != account_id {
        return Err(io::Error::new(
            ErrorKind::WouldBlock,
            "remote control account changed while resolving persisted preference",
        ));
    }
    let resolved_state = desired_state_from_persisted_enrollment(enrollment.as_ref());
    connect_options.desired_state_tx.send_if_modified(|state| {
        if *state != durable_enabled || *state == resolved_state {
            return false;
        }
        *state = resolved_state;
        true
    });
    Ok(())
}

pub(super) async fn replace_remote_control_enrollment_if_matches(
    state_db: Option<&StateRuntime>,
    remote_control_target: &RemoteControlTarget,
    auth_context: RemoteControlEnrollmentAuthContext<'_, '_>,
    current_enrollment: &CurrentRemoteControlEnrollment,
    enrollment: &RemoteControlEnrollment,
    connect_options: RemoteControlConnectOptions<'_>,
    status_publisher: &RemoteControlStatusPublisher,
) -> io::Result<()> {
    let Some(state_db) = state_db else {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            STATE_DB_REQUIRED,
        ));
    };
    let mut current_enrollment = current_enrollment.lock().await;
    if !current_enrollment
        .as_ref()
        .is_some_and(|current| same_remote_control_enrollment(current, enrollment))
    {
        return Ok(());
    }
    enroll_and_persist_remote_control_server(
        remote_control_target,
        state_db,
        auth_context,
        &mut current_enrollment,
        connect_options,
        status_publisher,
        RemoteControlEnrollmentSelection::ReplaceExisting,
    )
    .await
}

pub(super) async fn clear_remote_control_server_token_if_matches(
    current_enrollment: &CurrentRemoteControlEnrollment,
    enrollment: &RemoteControlEnrollment,
) -> io::Result<()> {
    let mut current_enrollment = current_enrollment.lock().await;
    let current_enrollment = current_enrollment
        .as_mut()
        .filter(|current| same_remote_control_enrollment(current, enrollment))
        .ok_or_else(|| {
            io::Error::other("missing remote control enrollment after websocket auth failure")
        })?;
    if current_enrollment.remote_control_token == enrollment.remote_control_token {
        current_enrollment.clear_server_token();
    }
    Ok(())
}

async fn enroll_and_persist_remote_control_server(
    remote_control_target: &RemoteControlTarget,
    state_db: &StateRuntime,
    auth_context: RemoteControlEnrollmentAuthContext<'_, '_>,
    enrollment: &mut RemoteControlEnrollmentLease<'_>,
    connect_options: RemoteControlConnectOptions<'_>,
    status_publisher: &RemoteControlStatusPublisher,
    selection: RemoteControlEnrollmentSelection,
) -> io::Result<()> {
    match selection {
        RemoteControlEnrollmentSelection::ReuseOrCreate => {
            if enrollment.is_some() {
                return Ok(());
            }
        }
        RemoteControlEnrollmentSelection::ReplaceExisting => {}
    }
    if !connect_options.desired_state_tx.borrow().is_enabled() {
        return Err(io::Error::new(
            ErrorKind::Interrupted,
            "remote control disabled before enrollment",
        ));
    }

    info!(target: LOG_TARGET,
        "creating new remote control enrollment: websocket_url={}, enroll_url={}, account_id={}",
        diagnostic_remote_control_url(&remote_control_target.websocket_url),
        diagnostic_remote_control_url(&remote_control_target.enroll_url),
        auth_context.auth.account_id
    );
    let client = connect_options
        .http_clients
        .client_for_url(&remote_control_target.enroll_url)
        .await
        .map_err(io::Error::other)?;
    let new_enrollment = match enroll_remote_control_server_with_client(
        &client,
        connect_options.request_state,
        remote_control_target,
        auth_context.auth,
        connect_options.installation_id,
        connect_options.server_name,
    )
    .await
    {
        Ok(new_enrollment) => new_enrollment,
        Err(err)
            if needs_account_auth_recovery(&err)
                && recover_remote_control_auth(
                    auth_context.recovery.auth_recovery,
                    auth_context.recovery.auth_change_rx,
                    auth_context.auth,
                )
                .await =>
        {
            return Err(state_repaired_error(retrying_after_auth_recovery(&err)));
        }
        Err(err) => return Err(err),
    };
    let persistence =
        acquire_persistence_lock(connect_options.desired_state_persistence_lock).await;
    let persistence_preference = match *connect_options.desired_state_tx.borrow() {
        RemoteControlDesiredState::Enabled {
            persistence_preference,
        } => persistence_preference,
        RemoteControlDesiredState::Unknown | RemoteControlDesiredState::Disabled
        | RemoteControlDesiredState::DeferredStartup(_) => {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "remote control disabled during enrollment",
            ));
        }
    };
    let _persistence = persist_remote_control_enrollment(
        enrollment,
        state_db,
        remote_control_target,
        &auth_context.auth.account_id,
        connect_options.app_server_client_name,
        &new_enrollment,
        persistence_preference,
        persistence,
    )
    .await
    .map_err(|err| io::Error::other(format!(
        "failed to persist remote control enrollment in sqlite state db: {err}"
    )))?;
    info!(target: LOG_TARGET,
        "created new remote control enrollment: websocket_url={}, account_id={}, server_id={}, environment_id={}",
        diagnostic_remote_control_url(&remote_control_target.websocket_url),
        new_enrollment.account_id,
        new_enrollment.server_id,
        new_enrollment.environment_id
    );
    status_publisher.publish_environment_id(Some(new_enrollment.environment_id.clone()));
    **enrollment = Some(new_enrollment);
    Ok(())
}
