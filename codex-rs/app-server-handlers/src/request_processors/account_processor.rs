//! Account status reads with the account admission they share (current_config, read epoch, backend client).

mod login;
mod login_registry;
mod rate_limit_resets;
mod rate_limits;
mod workspace_routing;

use super::Account;
use super::Arc;
use super::AuthManager;
use super::AuthMode;
use super::BackendClient;
use super::ClientResponsePayload;
use super::CodexAuth;
use super::Config;
use super::ConfigManager;
use super::Duration;
use super::GetAccountParams;
use super::GetAccountResponse;
use super::GetAuthStatusParams;
use super::GetAuthStatusResponse;
use super::JSONRPCErrorError;
use super::OutgoingMessageSender;
use super::RateLimitResetCreditsSummary;
use super::Result;
use super::ThreadManager;
use super::create_model_provider;
use super::internal_error;
use super::invalid_request;
use super::load_latest_config;
use chrono::DateTime;
use login_registry::ActiveLogin;
use login_registry::LoginRegistry;

const ACCOUNT_AUTH_CHANGED: &str = "authentication changed; retry the account request";

const ACCOUNT_BACKEND_REQUEST_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 10);

enum RefreshTokenRequestOutcome {
    NotAttemptedOrSucceeded,
    FailedTransiently,
    FailedPermanently,
}

impl RefreshTokenRequestOutcome {
    fn into_request_result(self) -> Result<(), JSONRPCErrorError> {
        match self {
            Self::NotAttemptedOrSucceeded | Self::FailedPermanently => Ok(()),
            Self::FailedTransiently => Err(internal_error(
                "failed to refresh account token; retry the request",
            )),
        }
    }
}

#[derive(Clone)]
pub(crate) struct AccountRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    config_manager: ConfigManager,
    backend_client: Arc<std::sync::Mutex<(String, BackendClient)>>,
    discovered_account: Arc<std::sync::Mutex<Option<workspace_routing::DiscoveredAccount>>>,
    active_login: Arc<LoginRegistry>,
}

impl AccountRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        outgoing: Arc<OutgoingMessageSender>,
        config: Arc<Config>,
        config_manager: ConfigManager,
    ) -> Self {
        let backend_client = BackendClient::new(
            config.chatgpt_base_url.clone(),
        );
        Self {
            auth_manager,
            thread_manager,
            outgoing,
            config_manager,
            backend_client: Arc::new(std::sync::Mutex::new((
                config.chatgpt_base_url.clone(),
                backend_client,
            ))),
            discovered_account: Default::default(),
            active_login: Arc::new(LoginRegistry {
                turn: Arc::new(tokio::sync::Semaphore::new(1)),
                active: Default::default(),
            }),
        }
    }


    async fn current_config(&self) -> Result<Config, JSONRPCErrorError> {
        let generation = self.config_manager.policy_generation();
        let config = load_latest_config(&self.config_manager, /*fallback_cwd*/ None).await?;
        let mut guard = self.active_login.transition().await;
        if self.config_manager.publish_account_login_restrictions(
            generation, &self.auth_manager, &config,
        ).map_err(|err| internal_error(format!("failed to update account login policy: {err}")))? {
            Self::cancel_active_login_locked(&mut guard.active).await;
            self.auth_manager.reload().await;
            self.config_manager.complete_auth_transition(
                self.auth_manager.clone(),
                config.chatgpt_base_url.clone(),
            ).await;
        }
        Ok(config)
    }

    fn backend_client_for_auth(&self, auth: &CodexAuth, config: &Config) -> BackendClient {
        let mut cached = self.backend_client.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cached.0 != config.chatgpt_base_url {
            *cached = (
                config.chatgpt_base_url.clone(),
                BackendClient::new(config.chatgpt_base_url.clone()),
            );
        }
        cached.1.clone().with_auth(auth)
    }

    /// An account read has no effect, so it is taken again with the new sign-in.
    async fn read_account<T>(
        &self,
        read: impl AsyncFn(/*first*/ bool) -> Result<T, JSONRPCErrorError>,
    ) -> Result<T, JSONRPCErrorError> {
        const MAX_READS: usize = 3;
        for reads in 1..MAX_READS {
            match read(reads == 1).await {
                Err(error) if error.message == ACCOUNT_AUTH_CHANGED => {
                    tracing::debug!(reads, "authentication changed during an account read");
                }
                result => return result,
            }
        }
        read(/*first*/ false).await
    }

    fn account_read_epoch(&self, auth: Option<&CodexAuth>) -> Result<u64, JSONRPCErrorError> {
        let (epoch, current) = self.auth_manager.policy_auth_snapshot().map_err(|error| internal_error(error.to_string()))?;
        if auth.map_or(current.is_some(), |auth| self.auth_manager.auth_revision_for_snapshot(auth).is_none()) {
            return Err(invalid_request(ACCOUNT_AUTH_CHANGED));
        }
        Ok(epoch)
    }

    fn finish_account_read<T>(&self, epoch: u64, response: T) -> Result<T, JSONRPCErrorError> {
        self.auth_manager.with_policy_auth_epoch(epoch, || response)
            .map_err(|_| invalid_request(ACCOUNT_AUTH_CHANGED))
    }

    pub(crate) async fn get_account(
        &self,
        params: GetAccountParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.read_account(async |first| {
            self.get_account_response(first && params.refresh_token).await
        })
        .await
        .map(|response| Some(response.into()))
    }

    pub(crate) async fn get_auth_status(
        &self,
        params: GetAuthStatusParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let include_token = params.include_token.unwrap_or(false);
        let do_refresh = params.refresh_token.unwrap_or(false);
        self.read_account(async |first| {
            self.get_auth_status_response(include_token, first && do_refresh).await
        })
        .await
        .map(|response| Some(response.into()))
    }

    async fn refresh_token_if_requested(&self, do_refresh: bool) -> RefreshTokenRequestOutcome {
        if do_refresh && let Err(err) = self.auth_manager.refresh_token().await {
            let failed_reason = err.failed_reason();
            if failed_reason.is_none() {
                tracing::warn!("failed to refresh token while getting account: {err}");
                return RefreshTokenRequestOutcome::FailedTransiently;
            }
            return RefreshTokenRequestOutcome::FailedPermanently;
        }
        RefreshTokenRequestOutcome::NotAttemptedOrSucceeded
    }

    async fn get_auth_status_response(
        &self,
        include_token: bool,
        do_refresh: bool,
    ) -> Result<GetAuthStatusResponse, JSONRPCErrorError> {
        self.current_config().await?;
        self.refresh_token_if_requested(do_refresh)
            .await
            .into_request_result()?;

        let auth = if do_refresh {
            self.auth_manager.auth_cached()
        } else {
            self.auth_manager.auth().await
        };
        let auth_epoch = self.account_read_epoch(auth.as_ref())?;
        let response = match auth {
            Some(auth) => {
                let auth_mode = AuthMode::from(auth.auth_mode());
                let project = |auth: &CodexAuth| match auth.get_token() {
                    Ok(token) if !token.is_empty() => {
                        let tok = if include_token { Some(token) } else { None };
                        (Some(auth_mode), tok)
                    }
                    Ok(_) => (None, None),
                    Err(err) => {
                        tracing::warn!("failed to get token for auth status: {err}");
                        (None, None)
                    }
                };
                let (reported_auth_method, token_opt) = if include_token {
                    // A cached identity is still reportable during a load
                    // failure, but exporting a credential requires a live
                    // publication under the same auth lock.
                    self.auth_manager.with_usable_auth(auth_epoch, |current, _, refresh_failed| {
                        if refresh_failed {
                            (Some(auth_mode), None)
                        } else {
                            project(current)
                        }
                    }).unwrap_or((Some(auth_mode), None))
                } else {
                    project(&auth)
                };                GetAuthStatusResponse {
                    requires_openai_auth: None,
                    auth_method: reported_auth_method,
                    auth_token: token_opt,
                }
            }
            None => GetAuthStatusResponse {
                requires_openai_auth: None,
                auth_method: None,
                auth_token: None,
            },
        };

        self.finish_account_read(auth_epoch, response)
    }

    async fn get_account_response(
        &self,
        do_refresh: bool,
    ) -> Result<GetAccountResponse, JSONRPCErrorError> {        self.refresh_token_if_requested(do_refresh)
            .await
            .into_request_result()?;

        let config = self.current_config().await?;
        let provider = create_model_provider(Some(self.auth_manager.clone()));
        let auth_epoch = self.account_read_epoch(self.auth_manager.auth_cached().as_ref())?;
        let account_state = match provider.account_state() {
            Ok(account_state) => account_state,
            Err(err) => return Err(invalid_request(err.to_string())),
        };
        let account = account_state.map(Account::from);
        let workspace_routing = if account.is_some() {
            self.workspace_routing(&config, auth_epoch, do_refresh).await
        } else {
            None
        };

        self.finish_account_read(auth_epoch, GetAccountResponse {
            requires_openai_auth: None,
            account,
            workspace_routing,
        })
    }

}
