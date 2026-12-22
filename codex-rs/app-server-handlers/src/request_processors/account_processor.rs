mod login;
mod rate_limit_resets;
mod workspace_routing;

use super::Account;
use super::AccountTokenUsageDailyBucket;
use super::AccountTokenUsageSummary;
use super::AddCreditsNudgeCreditType;
use super::AddCreditsNudgeEmailStatus;
use super::Arc;
use super::AuthManager;
use super::AuthMode;
use super::BackendAddCreditsNudgeCreditType;
use super::BackendClient;
use super::BackendRequestError;
use super::BackendWorkspaceMessage;
use super::BackendWorkspaceMessageType;
use super::BackendWorkspaceMessagesResponse;
use super::CancellationToken;
use super::ClientResponsePayload;
use super::CodexAuth;
use super::Config;
use super::ConfigManager;
use super::Duration;
use super::GetAccountParams;
use super::GetAccountRateLimitsResponse;
use super::GetAccountResponse;
use super::GetAccountTokenUsageResponse;
use super::GetAuthStatusParams;
use super::GetAuthStatusResponse;
use super::GetWorkspaceMessagesResponse;
use super::HashMap;
use super::JSONRPCErrorError;
use super::OutgoingMessageSender;
use super::RateLimitResetCreditsSummary;
use super::Result;
use super::SendAddCreditsNudgeEmailParams;
use super::SendAddCreditsNudgeEmailResponse;
use super::ShutdownHandle;
use super::ThreadManager;
use super::TokenUsageProfile;
use super::Uuid;
use super::WorkspaceMessage;
use super::WorkspaceMessageType;
use super::create_model_provider;
use super::internal_error;
use super::invalid_request;
use super::load_latest_config;
use chrono::DateTime;

const ACCOUNT_TOKEN_USAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 10);
const ACCOUNT_BACKEND_REQUEST_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 10);
const ACCOUNT_WORKSPACE_MESSAGES_FETCH_TIMEOUT: Duration =
    Duration::from_millis(/*millis*/ 1000);
enum ActiveLogin {
    Browser {
        shutdown_handle: ShutdownHandle,
        commit_settled: tokio::sync::watch::Receiver<bool>,
        login_id: Uuid,
    },
    DeviceCode {
        cancel: CancellationToken,
        login_id: Uuid,
        commit_admitted: bool,
    },
}

impl ActiveLogin {
    fn login_id(&self) -> Uuid {
        match self {
            ActiveLogin::Browser { login_id, .. } | ActiveLogin::DeviceCode { login_id, .. } => {
                *login_id
            }
        }
    }

    fn cancel(&self) {
        match self {
            ActiveLogin::Browser {
                shutdown_handle, ..
            } => shutdown_handle.shutdown(),
            ActiveLogin::DeviceCode { cancel, .. } => cancel.cancel(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum CancelLoginError {
    NotFound,
}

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

impl Drop for ActiveLogin {
    fn drop(&mut self) {
        self.cancel();
    }
}

// Only the transition owner can publish or replace a login. A cancelled
// transition returns the current registration before releasing its turn.
struct LoginRegistry {
    turn: Arc<tokio::sync::Semaphore>,
    active: std::sync::Mutex<Option<ActiveLogin>>,
}

struct LoginTransition {
    registry: Arc<LoginRegistry>,
    active: Option<ActiveLogin>,
    _turn: tokio::sync::OwnedSemaphorePermit,
}

impl LoginRegistry {
    async fn transition(self: &Arc<Self>) -> LoginTransition {
        let Ok(turn) = Arc::clone(&self.turn).acquire_owned().await else {
            unreachable!("login transition admission never closes");
        };
        let active = self.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        LoginTransition { registry: Arc::clone(self), active, _turn: turn }
    }
}

impl Drop for LoginTransition {
    fn drop(&mut self) {
        *self.registry.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            self.active.take();
    }
}

#[derive(Clone)]
pub(crate) struct AccountRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    config_manager: ConfigManager,
    backend_client: Arc<std::sync::Mutex<(String, codex_http_client::HttpClientFactory, BackendClient)>>,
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
            config.http_client_factory(),
        );
        Self {
            auth_manager,
            thread_manager,
            outgoing,
            config_manager,
            backend_client: Arc::new(std::sync::Mutex::new((
                config.chatgpt_base_url.clone(),
                config.http_client_factory(),
                backend_client,
            ))),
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
                config.http_client_factory(),
            ).await;
        }
        Ok(config)
    }

    fn backend_client_for_auth(&self, auth: &CodexAuth, config: &Config) -> BackendClient {
        let factory = config.http_client_factory();
        let mut cached = self.backend_client.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cached.0 != config.chatgpt_base_url || cached.1 != factory {
            *cached = (
                config.chatgpt_base_url.clone(),
                factory.clone(),
                BackendClient::new(config.chatgpt_base_url.clone(), factory),
            );
        }
        cached.2.clone().with_auth(auth)
    }

    fn account_read_epoch(&self, auth: Option<&CodexAuth>) -> Result<u64, JSONRPCErrorError> {
        let (epoch, current) = self.auth_manager.policy_auth_snapshot().map_err(|error| internal_error(error.to_string()))?;
        if auth.map_or(current.is_some(), |auth| self.auth_manager.auth_revision_for_snapshot(auth).is_none()) {
            return Err(invalid_request("authentication changed; retry the account request"));
        }
        Ok(epoch)
    }

    fn finish_account_read<T>(&self, epoch: u64, response: T) -> Result<T, JSONRPCErrorError> {
        self.auth_manager.with_policy_auth_epoch(epoch, || response)
            .map_err(|_| invalid_request("authentication changed; retry the account request"))
    }

    pub(crate) async fn get_account(
        &self,
        params: GetAccountParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.get_account_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn get_auth_status(
        &self,
        params: GetAuthStatusParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.get_auth_status_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn get_account_rate_limits(
        &self,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.get_account_rate_limits_response()
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn get_account_token_usage(
        &self,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.get_account_token_usage_response()
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn get_workspace_messages(
        &self,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.get_workspace_messages_response()
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn send_add_credits_nudge_email(
        &self,
        params: SendAddCreditsNudgeEmailParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.send_add_credits_nudge_email_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    async fn cancel_active_login_locked(active_login: &mut Option<ActiveLogin>) {
        if let Some(ActiveLogin::Browser { shutdown_handle, commit_settled, .. }) = active_login.as_mut()
            && !shutdown_handle.try_cancel()
        {
            // An admitted credential commit cannot be cancelled. Its completion
            // signal is independent of this registry lock and response delivery.
            let _ = commit_settled.wait_for(|settled| *settled).await;
        }
        if let Some(active_login) = active_login.take() {
            drop(active_login);
        }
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
        params: GetAuthStatusParams,
    ) -> Result<GetAuthStatusResponse, JSONRPCErrorError> {
        self.current_config().await?;
        let include_token = params.include_token.unwrap_or(false);
        let do_refresh = params.refresh_token.unwrap_or(false);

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
        params: GetAccountParams,
    ) -> Result<GetAccountResponse, JSONRPCErrorError> {
        let do_refresh = params.refresh_token;

        self.refresh_token_if_requested(do_refresh)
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
            self.workspace_routing(&config).await
        } else {
            None
        };

        self.finish_account_read(auth_epoch, GetAccountResponse {
            requires_openai_auth: None,
            account,
            workspace_routing,
        })
    }

    async fn get_account_rate_limits_response(
        &self,
    ) -> Result<GetAccountRateLimitsResponse, JSONRPCErrorError> {
        let config = self.current_config().await?;
        let Some(auth) = self.auth_manager.auth().await else {
            return Err(invalid_request(
                "codex account authentication required to read rate limits",
            ));
        };

        let client = self.backend_client_for_auth(&auth, &config)
            .with_request_timeout(ACCOUNT_BACKEND_REQUEST_TIMEOUT);

        let auth_epoch = self.account_read_epoch(Some(&auth))?;

        let required = async {
            let response = client
                .get_rate_limits_with_reset_credits()
                .await
                .map_err(|err| {
                    internal_error(format!("failed to fetch codex rate limits: {err}"))
                })?;
            if response.rate_limits.is_empty() {
                return Err(internal_error(
                    "failed to fetch codex rate limits: no snapshots returned",
                ));
            }
            Ok(response)
        };
        // Details cannot salvage a failed required response. Dropping this branch
        // cancels its local request instead of waiting for the optional timeout.
        let optional = async { Ok(Self::detailed_rate_limit_reset_credits(&client).await) };
        let (response, detailed_rate_limit_reset_credits) = tokio::try_join!(required, optional)?;

        let first_limit_id = response.rate_limits[0].limit_id.clone().unwrap_or_else(|| "codex".to_string());
        let mut rate_limits_by_limit_id = HashMap::new();
        let mut explicit_default_seen = false;
        for mut snapshot in response.rate_limits {
            let explicit_default = snapshot.limit_id.as_deref() == Some("codex");
            let limit_id = snapshot.limit_id.clone().unwrap_or_else(|| "codex".to_string());
            snapshot.limit_id = Some(limit_id.clone());
            // The first explicit default supersedes a legacy alias, but an
            // additional metered feature can share its ID and must not replace it.
            if explicit_default && !explicit_default_seen {
                explicit_default_seen = true;
                rate_limits_by_limit_id.insert(limit_id, snapshot);
            } else {
                rate_limits_by_limit_id.entry(limit_id).or_insert(snapshot);
            }
        }
        let rate_limits = rate_limits_by_limit_id.get("codex")
            .or_else(|| rate_limits_by_limit_id.get(&first_limit_id))
            .cloned().ok_or_else(|| internal_error("no canonical rate limit snapshot"))?;

        let rate_limit_reset_credits = detailed_rate_limit_reset_credits.or_else(|| {
            response
                .rate_limit_reset_credits
                .filter(|summary| summary.available_count >= 0)
                .map(|summary| RateLimitResetCreditsSummary {
                    available_count: summary.available_count,
                    credits: None,
                })
        });

        self.finish_account_read(auth_epoch, GetAccountRateLimitsResponse {
            rate_limits: rate_limits.into(),
            rate_limits_by_limit_id: Some(
                rate_limits_by_limit_id
                    .into_iter()
                    .map(|(limit_id, snapshot)| (limit_id, snapshot.into()))
                    .collect(),
            ),
            rate_limit_reset_credits,
        })
    }

    async fn get_account_token_usage_response(
        &self,
    ) -> Result<GetAccountTokenUsageResponse, JSONRPCErrorError> {
        let config = self.current_config().await?;
        let Some(auth) = self.auth_manager.auth().await else {
            return Err(invalid_request(
                "codex account authentication required to read token usage",
            ));
        };

        let client = self.backend_client_for_auth(&auth, &config);
        let auth_epoch = self.account_read_epoch(Some(&auth))?;
        let profile = tokio::time::timeout(
            ACCOUNT_TOKEN_USAGE_FETCH_TIMEOUT,
            client.get_token_usage_profile(),
        )
        .await
        .map_err(|_| internal_error("token usage profile fetch timed out"))?
        .map_err(|err| internal_error(format!("failed to fetch token usage profile: {err}")))?;
        self.finish_account_read(auth_epoch, Self::account_token_usage_response(profile))?
    }

    async fn get_workspace_messages_response(
        &self,
    ) -> Result<GetWorkspaceMessagesResponse, JSONRPCErrorError> {
        let config = self.current_config().await?;
        let Some(auth) = self.auth_manager.auth().await else {
            return Err(invalid_request(
                "codex account authentication required to read workspace messages",
            ));
        };

        let client = self.backend_client_for_auth(&auth, &config);
        let auth_epoch = self.account_read_epoch(Some(&auth))?;
        let messages = tokio::time::timeout(
            ACCOUNT_WORKSPACE_MESSAGES_FETCH_TIMEOUT,
            client.list_workspace_messages(),
        )
        .await
        .map_err(|_| internal_error("workspace messages fetch timed out"))?;

        self.finish_account_read(auth_epoch, match messages {
            Ok(messages) => {
                Self::workspace_messages_response(messages, /*feature_enabled*/ true)
            }
            Err(err) if workspace_messages_feature_disabled(&err) => {
                Self::workspace_messages_response(
                    BackendWorkspaceMessagesResponse {
                        messages: Vec::new(),
                    },
                    /*feature_enabled*/ false,
                )
            }
            Err(err) => Err(internal_error(format!(
                "failed to fetch workspace messages: {err}"
            ))),
        })?
    }

    fn account_token_usage_response(
        profile: TokenUsageProfile,
    ) -> Result<GetAccountTokenUsageResponse, JSONRPCErrorError> {
        if profile.metadata.as_ref().is_some_and(|metadata| metadata.has_stats_error()) {
            return Err(internal_error("token usage profile statistics are unavailable"));
        }
        let stats = profile.stats;
        let nonnegative = |value: Option<i64>| value.filter(|value| *value >= 0);
        let daily_usage_buckets = stats
            .daily_usage_buckets
            .map(|buckets| {
                buckets
                    .into_iter()
                    .map(|bucket| {
                        if bucket.tokens < 0 {
                            return Err(internal_error(
                                "token usage profile contains a negative daily token count",
                            ));
                        }
                        Ok(AccountTokenUsageDailyBucket {
                            start_date: bucket.start_date,
                            tokens: bucket.tokens,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        Ok(GetAccountTokenUsageResponse {
            summary: AccountTokenUsageSummary {
                lifetime_tokens: nonnegative(stats.lifetime_tokens),
                peak_daily_tokens: nonnegative(stats.peak_daily_tokens),
                longest_running_turn_sec: nonnegative(stats.longest_running_turn_sec),
                current_streak_days: nonnegative(stats.current_streak_days),
                longest_streak_days: nonnegative(stats.longest_streak_days),
            },
            daily_usage_buckets,
        })
    }

    fn workspace_messages_response(
        messages: BackendWorkspaceMessagesResponse,
        feature_enabled: bool,
    ) -> Result<GetWorkspaceMessagesResponse, JSONRPCErrorError> {
        Ok(GetWorkspaceMessagesResponse {
            feature_enabled,
            messages: messages
                .messages
                .into_iter()
                .map(workspace_message_from_backend)
                .collect::<Result<Vec<_>, _>>()?,
        })
    }

    async fn send_add_credits_nudge_email_response(
        &self,
        params: SendAddCreditsNudgeEmailParams,
    ) -> Result<SendAddCreditsNudgeEmailResponse, JSONRPCErrorError> {
        self.send_add_credits_nudge_email_inner(params)
            .await
            .map(|status| SendAddCreditsNudgeEmailResponse { status })
    }

    async fn send_add_credits_nudge_email_inner(
        &self,
        params: SendAddCreditsNudgeEmailParams,
    ) -> Result<AddCreditsNudgeEmailStatus, JSONRPCErrorError> {
        let config = self.current_config().await?;
        let Some(auth) = self.auth_manager.auth().await else {
            return Err(invalid_request(
                "codex account authentication required to notify workspace owner",
            ));
        };

        let client = self.backend_client_for_auth(&auth, &config)
            .with_request_timeout(ACCOUNT_BACKEND_REQUEST_TIMEOUT);

        match client
            .send_add_credits_nudge_email(Self::backend_credit_type(params.credit_type))
            .await
        {
            Ok(()) => Ok(AddCreditsNudgeEmailStatus::Sent),
            Err(err) if err.status().is_some_and(|status| status.as_u16() == 429) => {
                Ok(AddCreditsNudgeEmailStatus::CooldownActive)
            }
            Err(err) => Err(internal_error(format!(
                "failed to notify workspace owner: {err}"
            ))),
        }
    }

    fn backend_credit_type(value: AddCreditsNudgeCreditType) -> BackendAddCreditsNudgeCreditType {
        match value {
            AddCreditsNudgeCreditType::Credits => BackendAddCreditsNudgeCreditType::Credits,
            AddCreditsNudgeCreditType::UsageLimit => BackendAddCreditsNudgeCreditType::UsageLimit,
        }
    }
}

fn workspace_message_from_backend(
    message: BackendWorkspaceMessage,
) -> Result<WorkspaceMessage, JSONRPCErrorError> {
    Ok(WorkspaceMessage {
        message_id: message.message_id,
        message_type: workspace_message_type_from_backend(message.message_type),
        message_body: message.message_body,
        created_at: workspace_message_timestamp_from_backend(message.created_at)?,
        archived_at: workspace_message_timestamp_from_backend(message.archived_at)?,
    })
}

fn workspace_message_timestamp_from_backend(
    timestamp: Option<String>,
) -> Result<Option<i64>, JSONRPCErrorError> {
    timestamp
        .map(|timestamp| {
            DateTime::parse_from_rfc3339(&timestamp)
                .map(|timestamp| timestamp.timestamp())
                .map_err(|err| {
                    internal_error(format!(
                        "failed to parse workspace message timestamp `{timestamp}`: {err}"
                    ))
                })
        })
        .transpose()
}

fn workspace_message_type_from_backend(
    message_type: BackendWorkspaceMessageType,
) -> WorkspaceMessageType {
    match message_type {
        BackendWorkspaceMessageType::Headline => WorkspaceMessageType::Headline,
        BackendWorkspaceMessageType::Announcement => WorkspaceMessageType::Announcement,
        BackendWorkspaceMessageType::Unknown => WorkspaceMessageType::Unknown,
    }
}

fn workspace_messages_feature_disabled(err: &BackendRequestError) -> bool {
    err.status().is_some_and(|status| status.as_u16() == 404)
}

