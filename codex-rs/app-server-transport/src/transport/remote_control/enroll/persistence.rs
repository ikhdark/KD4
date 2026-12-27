//! Owns loading and saving the enrollment row in the state database.

use std::io;

use codex_state::RemoteControlEnrollmentRecord;
use codex_state::StateRuntime;
use tracing::info;
use tracing::warn;

use super::RemoteControlEnrollment;
use super::super::RemoteControlEnrollmentLease;
use super::super::diagnostic_remote_control_url;
use super::super::protocol::RemoteControlTarget;

pub(in crate::transport::remote_control) async fn load_persisted_remote_control_enrollment(
    state_db: &StateRuntime,
    remote_control_target: &RemoteControlTarget,
    account_id: &str,
    app_server_client_name: Option<&str>,
) -> io::Result<Option<RemoteControlEnrollment>> {
    let enrollment = match state_db
        .get_remote_control_enrollment(
            &remote_control_target.websocket_url,
            account_id,
            app_server_client_name,
        )
        .await
    {
        Ok(enrollment) => enrollment,
        Err(err) => {
            warn!(
                target: super::LOG_TARGET, "failed to load persisted remote control enrollment: websocket_url={}, account_id={}, app_server_client_name={:?}, err={err}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                account_id,
                app_server_client_name,
            );
            return Err(io::Error::other(err));
        }
    };

    match enrollment {
        Some(enrollment) => {
            info!(
                target: super::LOG_TARGET, "reusing persisted remote control enrollment: websocket_url={}, account_id={}, app_server_client_name={:?}, server_id={}, environment_id={}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                account_id,
                app_server_client_name,
                enrollment.server_id,
                enrollment.environment_id
            );
            Ok(Some(RemoteControlEnrollment::from_persisted(
                remote_control_target,
                enrollment,
            )))
        }
        None => {
            info!(
                target: super::LOG_TARGET, "no persisted remote control enrollment found: websocket_url={}, account_id={}, app_server_client_name={:?}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                account_id,
                app_server_client_name,
            );
            Ok(None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::transport::remote_control) async fn persist_remote_control_enrollment<G: Send + 'static>(
    lease: &RemoteControlEnrollmentLease<'_>,
    state_db: &StateRuntime,
    remote_control_target: &RemoteControlTarget,
    account_id: &str,
    app_server_client_name: Option<&str>,
    enrollment: &RemoteControlEnrollment,
    remote_control_enabled: Option<bool>,
    guards: G,
) -> io::Result<G> {
    let state_db = state_db.clone();
    let remote_control_target = remote_control_target.clone();
    let account_id = account_id.to_string();
    let app_server_client_name = app_server_client_name.map(str::to_string);
    let enrollment = enrollment.clone();
    let ((guards, _), ()) = lease
        .state
        .run_persistence(
            Some(&lease.lifecycle),
            (guards, lease.permit.clone()),
            async move {
                update_persisted_remote_control_enrollment(
                    &state_db,
                    &remote_control_target,
                    &account_id,
                    app_server_client_name.as_deref(),
                    &enrollment,
                    remote_control_enabled,
                )
                .await
            },
        )
        .await?;
    Ok(guards)
}

async fn update_persisted_remote_control_enrollment(
    state_db: &StateRuntime,
    remote_control_target: &RemoteControlTarget,
    account_id: &str,
    app_server_client_name: Option<&str>,
    enrollment: &RemoteControlEnrollment,
    remote_control_enabled: Option<bool>,
) -> io::Result<()> {
    if enrollment.account_id != account_id {
        return Err(io::Error::other(format!(
            "enrollment account_id does not match expected account_id `{account_id}`"
        )));
    }

    state_db
        .upsert_remote_control_enrollment(&RemoteControlEnrollmentRecord {
            websocket_url: remote_control_target.websocket_url.clone(),
            account_id: account_id.to_string(),
            app_server_client_name: app_server_client_name.map(str::to_string),
            server_id: enrollment.server_id.clone(),
            environment_id: enrollment.environment_id.clone(),
            server_name: enrollment.server_name.clone(),
            remote_control_enabled,
        })
        .await
        .map_err(io::Error::other)?;
    info!(
        target: super::LOG_TARGET, "persisted remote control enrollment: websocket_url={}, account_id={}, app_server_client_name={:?}, server_id={}, environment_id={}",
        diagnostic_remote_control_url(&remote_control_target.websocket_url),
        account_id,
        app_server_client_name,
        enrollment.server_id,
        enrollment.environment_id
    );
    Ok(())
}
