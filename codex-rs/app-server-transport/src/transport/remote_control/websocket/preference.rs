//! Owns resolving an unknown remote-control preference from the saved enrollment.

use tracing::info;
use tracing::warn;

use crate::transport::remote_control::auth::load_remote_control_auth;
use crate::transport::remote_control::enroll::RemoteControlEnrollment;
use super::RemoteControlWebsocket;
use super::reconnect::advance_reconnect_delay;
use super::super::desired_state::RemoteControlDesiredState;
use super::super::desired_state::desired_state_from_persisted_enrollment;

impl RemoteControlWebsocket {
    pub(in crate::transport::remote_control) async fn resolve_unknown_desired_state(
        &mut self,
        app_server_client_name: Option<&str>,
    ) -> bool {
        let remote_control_target = match super::super::protocol::normalize_remote_control_url(
            &self.remote_control_url,
        ) {
            Ok(remote_control_target) => remote_control_target,
            Err(err) => {
                warn!(
                    target: super::LOG_TARGET, "remote control preference cannot be resolved because the URL is invalid: {err}"
                );
                self.transition_unknown_to(RemoteControlDesiredState::Disabled);
                return true;
            }
        };
        self.remote_control_target = Some(remote_control_target.clone());
        let Some(state_db) = self.state_db.clone() else {
            self.transition_unknown_to(RemoteControlDesiredState::Disabled);
            return true;
        };

        let mut retry_attempt = 0;
        loop {
            if !matches!(
                *self.desired_state_rx.borrow(),
                RemoteControlDesiredState::Unknown
            ) {
                return true;
            }
            let auth = match load_remote_control_auth(&self.auth_manager).await {
                Ok(auth) => auth,
                Err(err) => {
                    info!(
                        target: super::LOG_TARGET, error = %err,
                        "waiting to resolve remote control preference until authentication is available"
                    );
                    if !self
                        .wait_for_preference_resolution_retry(&mut retry_attempt)
                        .await
                    {
                        return false;
                    }
                    continue;
                }
            };
            let mut current_enrollment = self.current_enrollment.lock().await;
            let enrollment = match state_db
                .get_remote_control_enrollment(
                    &remote_control_target.websocket_url,
                    &auth.account_id,
                    app_server_client_name,
                )
                .await
            {
                Ok(enrollment) => enrollment,
                Err(err) => {
                    warn!(
                        target: super::LOG_TARGET, error = %err,
                        "failed to resolve persisted remote control preference; retrying"
                    );
                    drop(current_enrollment);
                    if !self
                        .wait_for_preference_resolution_retry(&mut retry_attempt)
                        .await
                    {
                        return false;
                    }
                    continue;
                }
            };
            let desired_state = desired_state_from_persisted_enrollment(enrollment.as_ref());
            if desired_state.is_enabled()
                && matches!(
                    *self.desired_state_rx.borrow(),
                    RemoteControlDesiredState::Unknown
                )
            {
                *current_enrollment = enrollment.map(|record| {
                    RemoteControlEnrollment::from_persisted(&remote_control_target, record)
                });
            }
            drop(current_enrollment);
            self.transition_unknown_to(desired_state);
            return true;
        }
    }

    fn transition_unknown_to(&self, desired_state: RemoteControlDesiredState) {
        self.desired_state_tx.send_if_modified(|state| {
            if !matches!(*state, RemoteControlDesiredState::Unknown) {
                return false;
            }
            *state = desired_state;
            true
        });
    }

    /// Auth published by this process retries at once. The capped backoff still
    /// notices credentials written elsewhere, as the connect loop does, without
    /// reloading auth every second for a session that never signs in.
    async fn wait_for_preference_resolution_retry(&mut self, retry_attempt: &mut u64) -> bool {
        // Keep the existing polling cadence for preference resolution.
        let retry_number = (*retry_attempt).max(1);
        let retry_delay = advance_reconnect_delay(retry_attempt, retry_number);
        tokio::select! {
            _ = self.shutdown_token.cancelled() => false,
            changed = self.desired_state_rx.changed() => changed.is_ok(),
            changed = self.auth_change_rx.changed() => {
                *retry_attempt = 0;
                changed.is_ok()
            }
            _ = tokio::time::sleep(retry_delay) => true,
        }
    }
}
