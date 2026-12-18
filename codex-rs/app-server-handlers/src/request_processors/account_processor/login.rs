use super::AccountRequestProcessor;
use super::ActiveLogin;
use super::CancelLoginError;
use super::LoginRegistry;
use crate::request_processors::AccountLoginCompletedNotification;
use crate::request_processors::AccountUpdatedNotification;
use crate::request_processors::Arc;
use crate::request_processors::AuthManager;
use crate::request_processors::AuthMode;
use crate::request_processors::CLIENT_ID;
use crate::request_processors::CODEX_OPEN_APP_URL;
use crate::request_processors::CancelLoginAccountParams;
use crate::request_processors::CancelLoginAccountResponse;
use crate::request_processors::CancelLoginAccountStatus;
use crate::request_processors::CancellationToken;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::CodexAuth;
use crate::request_processors::Config;
use crate::request_processors::ConfigManager;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::Duration;
use crate::request_processors::IoError;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::LoginAccountParams;
use crate::request_processors::LoginAccountResponse;
use crate::request_processors::LoginAppBrand;
use crate::request_processors::LoginServerOptions;
use crate::request_processors::LoginSuccessPage;
use crate::request_processors::LoginSuccessPageBrand;
use crate::request_processors::LogoutAccountResponse;
use crate::request_processors::OutgoingMessageSender;
use crate::request_processors::Result;
use crate::request_processors::ServerNotification;
use crate::request_processors::ThreadManager;
use crate::request_processors::Uuid;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::oneshot;
use crate::request_processors::prepare_device_code_login;
use crate::request_processors::request_device_code;
use crate::request_processors::run_login_server_async;
use crate::request_processors::warn;

// Duration before a browser ChatGPT login attempt is abandoned.
const LOGIN_CHATGPT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

// Login overrides are intentionally available only in debug builds.
#[cfg(debug_assertions)]
const LOGIN_ISSUER_OVERRIDE_ENV_VAR: &str = "CODEX_APP_SERVER_LOGIN_ISSUER";
#[cfg(debug_assertions)]
const LOGIN_OPEN_APP_URL_OVERRIDE_ENV_VAR: &str = "CODEX_APP_SERVER_DEV_OPEN_APP_URL";

impl AccountRequestProcessor {
    pub(crate) async fn login_account(
        &self,
        request_id: ConnectionRequestId,
        params: LoginAccountParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.login_v2(request_id, params).await.map(|()| None)
    }

    pub(crate) async fn logout_account(
        &self,
        request_id: ConnectionRequestId,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.logout_v2(request_id).await.map(|()| None)
    }

    pub(crate) async fn cancel_login_account(
        &self,
        params: CancelLoginAccountParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.cancel_login_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn cancel_active_login(&self) {
        let mut guard = self.active_login.transition().await;
        Self::cancel_active_login_locked(&mut guard.active).await;
    }


    async fn invalidate_account_plugin_caches(
        manager: &Arc<codex_core_plugins::PluginsManager>,
    ) -> bool {
        let manager = Arc::clone(manager);
        match tokio::task::spawn_blocking(move || {
            manager.invalidate_account_scoped_remote_plugin_caches()
        })
        .await
        {
            Ok(changed) => changed,
            Err(error) => {
                tracing::warn!(target: "codex_app_server_handlers::request_processors::account_processor", %error, "remote plugin cache invalidation worker failed");
                false
            }
        }
    }

    fn current_account_updated_notification(&self) -> AccountUpdatedNotification {
        let auth = self.auth_manager.auth_cached();
        AccountUpdatedNotification {
            auth_mode: auth
                .as_ref()
                .map(CodexAuth::auth_mode)
                .map(AuthMode::from),
            plan_type: auth.as_ref().and_then(CodexAuth::account_plan_type),
        }
    }

    async fn maybe_refresh_plugin_caches_for_current_config(
        config_manager: &ConfigManager,
        thread_manager: &Arc<ThreadManager>,
        auth: Option<CodexAuth>,
    ) {
        let plugins_manager = thread_manager.plugins_manager();
        let auth_mode_changed =
            plugins_manager.set_auth_mode(auth.as_ref().map(CodexAuth::auth_mode));
        let remote_plugins_changed = Self::invalidate_account_plugin_caches(&plugins_manager).await;
        if auth_mode_changed || remote_plugins_changed {
            Self::spawn_effective_plugins_changed_task(
                Arc::clone(thread_manager),
                config_manager.clone(),
            );
        }

        match config_manager
            .load_latest_config(/*fallback_cwd*/ None)
            .await
        {
            Ok(config) => {
                let refresh_thread_manager = Arc::clone(thread_manager);
                let refresh_config_manager = config_manager.clone();
                plugins_manager.maybe_start_remote_plugin_caches_refresh(
                    &config.plugins_config_input(),
                    auth,
                    Some(Arc::new(move || {
                        Self::spawn_effective_plugins_changed_task(
                            Arc::clone(&refresh_thread_manager),
                            refresh_config_manager.clone(),
                        );
                    })),
                );
            }
            Err(err) => {
                warn!(target: "codex_app_server_handlers::request_processors::account_processor",
                    "failed to reload config after account changed, skipping remote installed plugins cache refresh: {err}"
                );
            }
        }
    }

    fn spawn_effective_plugins_changed_task(
        thread_manager: Arc<ThreadManager>,
        config_manager: ConfigManager,
    ) {
        tokio::spawn(async move {
            thread_manager.plugins_manager().clear_cache();
            thread_manager.skills_service().clear_cache();
            if thread_manager.list_thread_ids().await.is_empty() {
                return;
            }
            crate::mcp_refresh::queue_best_effort_refresh(&thread_manager, &config_manager).await;
        });
    }

    async fn login_v2(
        &self,
        request_id: ConnectionRequestId,
        params: LoginAccountParams,
    ) -> Result<(), JSONRPCErrorError> {
        match params {
            LoginAccountParams::Chatgpt {
                app_brand,
                codex_streamlined_login,
                use_hosted_login_success_page,
            } => {
                let login_success_page = if use_hosted_login_success_page {
                    let app_brand = match app_brand.unwrap_or_default() {
                        LoginAppBrand::Codex => LoginSuccessPageBrand::Codex,
                        LoginAppBrand::Chatgpt => LoginSuccessPageBrand::Chatgpt,
                    };
                    LoginSuccessPage::Hosted {
                        url: CODEX_OPEN_APP_URL.parse().map_err(|err| {
                            internal_error(format!("invalid Codex open app URL: {err}"))
                        })?,
                        app_brand,
                    }
                } else {
                    LoginSuccessPage::default()
                };
                self.login_chatgpt_v2(request_id, codex_streamlined_login, login_success_page)
                    .await;
            }
            LoginAccountParams::ChatgptDeviceCode => {
                self.login_chatgpt_device_code_v2(request_id).await;
            }
        }
        Ok(())
    }

    fn validate_chatgpt_login(&self) -> Result<(), JSONRPCErrorError> {
        if !self.auth_manager.is_chatgpt_login_allowed() {
            return Err(invalid_request(
                "Authentication requirements do not permit ChatGPT login.",
            ));
        }
        Ok(())
    }

    // Build options for a ChatGPT login attempt; performs validation.
    fn login_chatgpt_common(
        &self,
        config: &Config,
        codex_streamlined_login: bool,
        login_success_page: LoginSuccessPage,
    ) -> std::result::Result<LoginServerOptions, JSONRPCErrorError> {
        self.validate_chatgpt_login()?;

        let opts = LoginServerOptions {
            open_browser: false,
            codex_streamlined_login,
            login_success_page,
            ..LoginServerOptions::new(
                config.codex_home.to_path_buf(),
                CLIENT_ID.to_string(),
                self.auth_manager.effective_chatgpt_workspaces(),
                config.auth_route_config(),
            )
        };
        #[cfg(debug_assertions)]
        let opts = {
            let mut opts = opts;
            if let Ok(issuer) = std::env::var(LOGIN_ISSUER_OVERRIDE_ENV_VAR)
                && !issuer.trim().is_empty()
            {
                opts.issuer = issuer;
            }
            if let LoginSuccessPage::Hosted { url, .. } = &mut opts.login_success_page
                && let Ok(open_app_url) = std::env::var(LOGIN_OPEN_APP_URL_OVERRIDE_ENV_VAR)
                && !open_app_url.trim().is_empty()
            {
                *url = open_app_url
                    .parse()
                    .map_err(|err| internal_error(format!("invalid Codex open app URL: {err}")))?;
            }
            opts
        };

        Ok(opts)
    }

    fn login_chatgpt_device_code_start_error(err: IoError) -> JSONRPCErrorError {
        let is_not_found = err.kind() == std::io::ErrorKind::NotFound;
        if is_not_found {
            invalid_request(err.to_string())
        } else {
            internal_error(format!("failed to request device code: {err}"))
        }
    }

    async fn login_chatgpt_v2(
        &self,
        request_id: ConnectionRequestId,
        codex_streamlined_login: bool,
        login_success_page: LoginSuccessPage,
    ) {
        let (response_enqueued_tx, response_enqueued_rx) = oneshot::channel();
        let result = self
            .login_chatgpt_response(
                codex_streamlined_login,
                login_success_page,
                response_enqueued_rx,
            )
            .await;
        self.outgoing.send_result(request_id, result).await;
        let _ = response_enqueued_tx.send(());
    }

    async fn login_chatgpt_response(
        &self,
        codex_streamlined_login: bool,
        login_success_page: LoginSuccessPage,
        response_enqueued: oneshot::Receiver<()>,
    ) -> Result<LoginAccountResponse, JSONRPCErrorError> {
        let config = self.current_config().await?;
        let mut guard = self.active_login.transition().await;
        // Validate first, as the other login flows do: a rejected request
        // must not cancel the login already in flight.
        let opts =
            self.login_chatgpt_common(&config, codex_streamlined_login, login_success_page)?;
        Self::cancel_active_login_locked(&mut guard.active).await;
        // Register immediately after startup, before yielding to another
        // transition; no admitted browser writer may be left unaccounted for.
        let server = run_login_server_async(opts)
            .await
            .map_err(|err| internal_error(format!("failed to start login server: {err}")))?;
        let login_id = Uuid::new_v4();
        let shutdown_handle = server.cancel_handle();
        let (commit_settled_tx, commit_settled) = tokio::sync::watch::channel(false);
        guard.active = Some(ActiveLogin::Browser {
            shutdown_handle: shutdown_handle.clone(),
            commit_settled,
            login_id,
        });
        drop(guard);

        let outgoing_clone = self.outgoing.clone();
        let config_manager = self.config_manager.clone();
        let thread_manager = Arc::clone(&self.thread_manager);
        let chatgpt_base_url = config.chatgpt_base_url.clone();
        let http_client_factory = config.http_client_factory();
        let active_login = self.active_login.clone();
        let auth_url = server.auth_url.clone();
        tokio::spawn(async move {
            // Observe commit completion even when response delivery is stalled:
            // transitions can wait on this task while holding the registry.
            let completion = server.block_until_done_with_callback_result();
            tokio::pin!(completion);
            let (success, error_msg) =
                match tokio::time::timeout(LOGIN_CHATGPT_TIMEOUT, &mut completion).await {
                    Ok(Ok(_)) => (true, None),
                    Ok(Err(err)) => (false, Some(format!("Login server error: {err}"))),
                    Err(_elapsed) => {
                        if shutdown_handle.try_cancel() {
                            (false, Some("Login timed out".to_string()))
                        } else {
                            match completion.await {
                                Ok(_) => (true, None),
                                Err(err) => (false, Some(format!("Login server error: {err}"))),
                            }
                        }
                    }
                };
            commit_settled_tx.send_replace(true);
            let _ = response_enqueued.await;

            Self::send_chatgpt_login_completion_notifications(
                &outgoing_clone,
                active_login.clone(),
                config_manager,
                thread_manager,
                chatgpt_base_url,
                http_client_factory,
                login_id,
                success,
                error_msg,
            )
            .await;

            // Clear the active login if it matches this attempt. It may have been replaced or cancelled.
            let mut guard = active_login.transition().await;
            if guard.active.as_ref().map(ActiveLogin::login_id) == Some(login_id) {
                guard.active = None;
            }
        });

        Ok(LoginAccountResponse::Chatgpt {
            login_id: login_id.to_string(),
            auth_url,
        })
    }

    async fn login_chatgpt_device_code_v2(&self, request_id: ConnectionRequestId) {
        let (response_enqueued_tx, response_enqueued_rx) = oneshot::channel();
        let result = self
            .login_chatgpt_device_code_response(response_enqueued_rx)
            .await;
        self.outgoing.send_result(request_id, result).await;
        let _ = response_enqueued_tx.send(());
    }

    async fn login_chatgpt_device_code_response(
        &self,
        response_enqueued: oneshot::Receiver<()>,
    ) -> Result<LoginAccountResponse, JSONRPCErrorError> {
        let config = self.current_config().await?;
        let opts = self
            .login_chatgpt_common(
                &config,
                /*codex_streamlined_login*/ false,
                LoginSuccessPage::default(),
            )?;
        let device_code = request_device_code(&opts)
            .await
            .map_err(Self::login_chatgpt_device_code_start_error)?;
        let login_id = Uuid::new_v4();
        let cancel = CancellationToken::new();

        {
            let mut guard = self.active_login.transition().await;
            // Account policy publication uses this same lock. Check the
            // options before disturbing any login that started while we waited.
            self.validate_chatgpt_login()?;
            if opts.forced_chatgpt_workspace_id
                != self.auth_manager.effective_chatgpt_workspaces()
            {
                return Err(invalid_request(
                    "ChatGPT login workspace restrictions changed. Restart device-code login.",
                ));
            }
            Self::cancel_active_login_locked(&mut guard.active).await;
            guard.active = Some(ActiveLogin::DeviceCode {
                cancel: cancel.clone(),
                login_id,
                commit_admitted: false,
            });
        }

        let verification_url = device_code.verification_url.clone();
        let user_code = device_code.user_code.clone();

        let outgoing_clone = self.outgoing.clone();
        let config_manager = self.config_manager.clone();
        let thread_manager = Arc::clone(&self.thread_manager);
        let chatgpt_base_url = config.chatgpt_base_url.clone();
        let http_client_factory = config.http_client_factory();
        let active_login = self.active_login.clone();
        tokio::spawn(async move {
            let _ = response_enqueued.await;
            let result = async {
                let pending = tokio::select! {
                    _ = cancel.cancelled() => {
                        return Err(IoError::new(std::io::ErrorKind::Interrupted, "Login was not completed"));
                    }
                    result = prepare_device_code_login(opts, device_code) => result?,
                };
                // Keep the admitted writer in cancellation accounting until it
                // settles. Logout/replacement must join it before mutating auth.
                let mut guard = active_login.transition().await;
                if guard.active.as_ref().map(ActiveLogin::login_id) != Some(login_id) {
                    return Err(IoError::new(std::io::ErrorKind::Interrupted, "Login was not completed"));
                }
                if let Some(ActiveLogin::DeviceCode { commit_admitted, .. }) = guard.active.as_mut() {
                    *commit_admitted = true;
                }
                let result = pending.persist().await;
                drop(guard);
                result
            }.await;
            let (success, error_msg) = match result {
                Ok(()) => (true, None),
                Err(error) => (false, Some(error.to_string())),
            };

            Self::send_chatgpt_login_completion_notifications(
                &outgoing_clone,
                active_login.clone(),
                config_manager,
                thread_manager,
                chatgpt_base_url,
                http_client_factory,
                login_id,
                success,
                error_msg,
            )
            .await;

            let mut guard = active_login.transition().await;
            if guard.active.as_ref().map(ActiveLogin::login_id) == Some(login_id) {
                guard.active = None;
            }
        });

        Ok(LoginAccountResponse::ChatgptDeviceCode {
            login_id: login_id.to_string(),
            verification_url,
            user_code,
        })
    }

    async fn cancel_login_chatgpt_common(
        &self,
        login_id: Uuid,
    ) -> std::result::Result<(), CancelLoginError> {
        let mut guard = self.active_login.transition().await;
        if guard.active.as_ref().map(ActiveLogin::login_id) == Some(login_id) {
            if matches!(guard.active.as_ref(), Some(ActiveLogin::DeviceCode { commit_admitted: true, .. })) {
                return Err(CancelLoginError::NotFound);
            }
            if let Some(ActiveLogin::Browser {
                shutdown_handle, ..
            }) = guard.active.as_ref()
                && !shutdown_handle.try_cancel()
            {
                return Err(CancelLoginError::NotFound);
            }
            if let Some(active) = guard.active.take() {
                drop(active);
            }
            Ok(())
        } else {
            Err(CancelLoginError::NotFound)
        }
    }

    async fn cancel_login_response(
        &self,
        params: CancelLoginAccountParams,
    ) -> Result<CancelLoginAccountResponse, JSONRPCErrorError> {
        let login_id = params.login_id;
        let uuid = Uuid::parse_str(&login_id)
            .map_err(|_| invalid_request(format!("invalid login id: {login_id}")))?;
        let status = match self.cancel_login_chatgpt_common(uuid).await {
            Ok(()) => CancelLoginAccountStatus::Canceled,
            Err(CancelLoginError::NotFound) => CancelLoginAccountStatus::NotFound,
        };
        Ok(CancelLoginAccountResponse { status })
    }

    async fn send_current_account_updated(&self) {
        let Some(permit) = self.outgoing.reserve_server_notification().await else { return; };
        let _guard = self.active_login.transition().await;
        permit.send(ServerNotification::AccountUpdated(self.current_account_updated_notification()));
    }

    async fn publish_saved_login(
        auth_manager: &AuthManager,
        expected_mode: AuthMode,
    ) -> Result<(), String> {
        let published = auth_manager.reload_after_identity_transition().await
            .map_err(|err| format!("failed to publish saved login: {err}"))?;
        if published.map(AuthMode::from) != Some(expected_mode) {
            return Err("saved login did not become the active authentication method".into());
        }
        Ok(())
    }

    // Login completion must carry both the transport dependencies and the
    // complete outcome payload into the detached notification task.
    #[allow(clippy::too_many_arguments)]
    async fn send_chatgpt_login_completion_notifications(
        outgoing: &OutgoingMessageSender,
        active_login: Arc<LoginRegistry>,
        config_manager: ConfigManager,
        thread_manager: Arc<ThreadManager>,
        chatgpt_base_url: String,
        http_client_factory: codex_http_client::HttpClientFactory,
        login_id: Uuid,
        success: bool,
        error_msg: Option<String>,
    ) {
        let mut guard = active_login.transition().await;
        let is_current = guard.active.as_ref().map(ActiveLogin::login_id) == Some(login_id);
        let (success, error_msg) = if success {
            if !is_current {
                (false, Some("login was superseded before publication".into()))
            } else {
                match Self::publish_saved_login(&thread_manager.auth_manager(), AuthMode::Chatgpt).await {
                    Ok(()) => (true, None),
                    Err(error) => (false, Some(error)),
                }
            }
        } else {
            (false, error_msg)
        };
        let publish_account_updated = success;
        if publish_account_updated {
            let auth_manager = thread_manager.auth_manager();
            config_manager
                .complete_auth_transition(
                    auth_manager.clone(),
                    chatgpt_base_url,
                    http_client_factory,
                )
                .await;

            let auth = auth_manager.auth_cached();
            Self::maybe_refresh_plugin_caches_for_current_config(
                &config_manager,
                &thread_manager,
                auth.clone(),
            )
            .await;
        }
        if is_current {
            guard.active.take();
        }
        drop(guard);
        let payload_v2 = AccountLoginCompletedNotification {
            login_id: Some(login_id.to_string()),
            success,
            error: error_msg,
        };
        outgoing
            .send_server_notification(ServerNotification::AccountLoginCompleted(payload_v2))
            .await;
        if publish_account_updated
            && let Some(permit) = outgoing.reserve_server_notification().await
        {
            let _guard = active_login.transition().await;
            let auth = thread_manager.auth_manager().auth_cached();
            permit.send(ServerNotification::AccountUpdated(AccountUpdatedNotification {
                auth_mode: auth.as_ref().map(CodexAuth::auth_mode).map(AuthMode::from),
                plan_type: auth.as_ref().and_then(CodexAuth::account_plan_type),
            }));
        }
    }

    async fn logout_common(&self) -> std::result::Result<Option<AuthMode>, JSONRPCErrorError> {
        // A failed managed-config load must not prevent signing out.
        // Login and read requests still require fresh managed policy.
        let (chatgpt_base_url, http_client_factory) = match self.current_config().await {
            Ok(config) => (config.chatgpt_base_url.clone(), config.http_client_factory()),
            Err(error) => {
                tracing::warn!(target: "codex_app_server_handlers::request_processors::account_processor", code = error.code, "logging out without a fresh account configuration");
                let cached = self.backend_client.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (cached.0.clone(), cached.1.clone())
            }
        };
        let mut guard = self.active_login.transition().await;
        Self::cancel_active_login_locked(&mut guard.active).await;
        let processor = self.clone();
        tokio::spawn(async move {
            processor.auth_manager.logout_with_revoke().await
                .map_err(|err| internal_error(format!("logout failed: {err}")))?;
            processor.config_manager
                .complete_auth_transition(
                    processor.auth_manager.clone(),
                    chatgpt_base_url,
                    http_client_factory,
                )
                .await;
            drop(guard);

            Self::maybe_refresh_plugin_caches_for_current_config(
                &processor.config_manager,
                &processor.thread_manager,
                processor.auth_manager.auth_cached(),
            )
            .await;

            Ok(processor.auth_manager.auth_cached().as_ref()
                .map(CodexAuth::auth_mode)
                .map(AuthMode::from))
        })
        .await
        .map_err(|err| internal_error(format!("logout task failed: {err}")))?
    }

    async fn logout_v2(&self, request_id: ConnectionRequestId) -> Result<(), JSONRPCErrorError> {
        let result = self.logout_common().await;
        let publish_account_updated = result.is_ok();
        self.outgoing
            .send_result(request_id, result.map(|_| LogoutAccountResponse {}))
            .await;

        if publish_account_updated {
            self.send_current_account_updated().await;
        }
        Ok(())
    }
}
