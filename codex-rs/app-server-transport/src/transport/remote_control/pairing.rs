use super::RemoteControlEnrollmentLease;
use super::RemoteControlEnrollmentSelection;
use super::RemoteControlEnrollmentState;
use super::RemoteControlHandle;
use super::auth;
use super::enroll;
use super::protocol;
use super::publish_current_enrollment;
use super::same_remote_control_enrollment;
use super::enrollment_state::replace_current_enrollment;
use super::auth::load_remote_control_auth;
use super::auth::recover_remote_control_auth;
use super::desired_state::RemoteControlDesiredState;
use super::desired_state::acquire_persistence_lock;
use super::enroll::RemoteControlEnrollment;
use super::enroll::load_persisted_remote_control_enrollment;
use super::enroll::persist_remote_control_enrollment;
use super::server_api::enroll_remote_control_server_with_client;
use super::server_api::needs_account_auth_recovery;
use super::server_api::refresh_remote_control_server_with_client;
use super::protocol::RemoteControlPairingStatusCode;
use super::protocol::normalize_remote_control_url;
use codex_app_server_protocol_types::RemoteControlPairingStartParams;
use codex_app_server_protocol_types::RemoteControlPairingStartResponse;
use codex_app_server_protocol_types::RemoteControlPairingStatusParams;
use codex_app_server_protocol_types::RemoteControlPairingStatusResponse;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use std::io;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(super) enum RemoteControlHttpClientSource<'a> {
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

impl RemoteControlHandle {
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
    pub(super) async fn load_or_enroll_server_with_source(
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

    pub(super) fn pairing_persistence_key(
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

    fn pairing_disabled_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "remote control pairing requires remote control to be enabled",
        )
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
            Err(err) if needs_account_auth_recovery(&err) => {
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
            .is_err_and(needs_account_auth_recovery)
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
