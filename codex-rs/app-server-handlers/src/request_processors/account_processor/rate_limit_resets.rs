use codex_app_server_protocol_types::ConsumeAccountRateLimitResetCreditParams;
use codex_app_server_protocol_types::ConsumeAccountRateLimitResetCreditResponse;
use codex_app_server_protocol_types::ConsumeAccountRateLimitResetCreditOutcome;
use codex_backend_client::ConsumeRateLimitResetCreditCode as BackendConsumeRateLimitResetCreditCode;
use codex_backend_client::RequestError as BackendRequestError;
use codex_backend_client::RateLimitResetCreditDetails as BackendRateLimitResetCreditDetails;
use codex_backend_client::RateLimitResetCreditsDetails as BackendRateLimitResetCreditsDetails;
use codex_app_server_protocol_types::RateLimitResetCredit;
use codex_app_server_protocol_types::RateLimitResetCreditStatus;
use codex_app_server_protocol_types::RateLimitResetType;
use super::AccountRequestProcessor;
use super::BackendClient;
use super::ClientResponsePayload;
use super::DateTime;
use super::Duration;
use super::JSONRPCErrorError;
use super::RateLimitResetCreditsSummary;
use super::Result;
use super::internal_error;
use super::invalid_request;
use super::super::projects::IDEMPOTENCY_KEY_EMPTY;

const RATE_LIMIT_RESET_REQUEST_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 10);
const RATE_LIMIT_RESET_TIME_LIMIT: Duration = Duration::from_secs(/*secs*/ 30);
const RATE_LIMIT_RESET_RETRY_PAUSE: Duration = Duration::from_secs(/*secs*/ 1);
const RATE_LIMIT_RESET_DETAILS_REQUEST_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 5);

impl AccountRequestProcessor {
    pub(super) async fn detailed_rate_limit_reset_credits(
        client: &BackendClient,
    ) -> Option<RateLimitResetCreditsSummary> {
        let details = match tokio::time::timeout(
            RATE_LIMIT_RESET_DETAILS_REQUEST_TIMEOUT,
            client.list_rate_limit_reset_credits(),
        )
        .await
        {
            Ok(Ok(details)) => details,
            Ok(Err(err)) => {
                tracing::warn!(
                    "failed to fetch rate limit reset credit details; falling back to the usage response: {err}"
                );
                return None;
            }
            Err(_) => {
                tracing::warn!(
                    "rate limit reset credit detail request timed out; falling back to the usage response"
                );
                return None;
            }
        };

        match rate_limit_reset_credits_from_backend(details) {
            Ok(summary) => Some(summary),
            Err(err) => {
                tracing::warn!(
                    "failed to parse rate limit reset credit details; falling back to the usage response: {err}"
                );
                None
            }
        }
    }

    pub(crate) async fn consume_account_rate_limit_reset_credit(
        &self,
        params: ConsumeAccountRateLimitResetCreditParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if params.idempotency_key.is_empty() {
            return Err(invalid_request(IDEMPOTENCY_KEY_EMPTY));
        }
        if params.credit_id.as_deref().is_some_and(str::is_empty) {
            return Err(invalid_request("creditId must not be empty"));
        }

        let client = self.rate_limit_reset_backend_client().await?;
        // The service answers a repeated key with the outcome of the first call, so a lost
        // answer is asked for again. Only a refusal by the service ends the attempts early.
        let give_up = tokio::time::Instant::now() + RATE_LIMIT_RESET_TIME_LIMIT;
        let response = loop {
            let attempt = tokio::time::timeout(RATE_LIMIT_RESET_REQUEST_TIMEOUT, async {
                match params.credit_id.as_deref() {
                    Some(credit_id) => {
                        client
                            .consume_rate_limit_reset_credit_by_id(&params.idempotency_key, credit_id)
                            .await
                    }
                    None => {
                        client
                            .consume_rate_limit_reset_credit(&params.idempotency_key)
                            .await
                    }
                }
            })
            .await;
            let lost = match attempt {
                Ok(Ok(response)) => break response,
                Ok(Err(err)) if was_refused(&err) => {
                    return Err(internal_error(format!("failed to consume rate limit reset: {err}")));
                }
                Ok(Err(err)) => err.to_string(),
                Err(_) => "timed out".to_string(),
            };
            tracing::warn!("rate limit reset consume got no outcome: {lost}");
            tokio::time::sleep(RATE_LIMIT_RESET_RETRY_PAUSE).await;
            if tokio::time::Instant::now() >= give_up {
                return Err(internal_error(format!(
                    "rate limit reset consume got no outcome in {} s ({lost}), so it is unknown. Any retry must use the same idempotencyKey and the same credit selection",
                    RATE_LIMIT_RESET_TIME_LIMIT.as_secs(),
                )));
            }
        };
        let outcome = match response.code {
            BackendConsumeRateLimitResetCreditCode::Reset => {
                ConsumeAccountRateLimitResetCreditOutcome::Reset
            }
            BackendConsumeRateLimitResetCreditCode::NothingToReset => {
                ConsumeAccountRateLimitResetCreditOutcome::NothingToReset
            }
            BackendConsumeRateLimitResetCreditCode::NoCredit => {
                ConsumeAccountRateLimitResetCreditOutcome::NoCredit
            }
            BackendConsumeRateLimitResetCreditCode::AlreadyRedeemed => {
                ConsumeAccountRateLimitResetCreditOutcome::AlreadyRedeemed
            }
        };
        Ok(Some(
            ConsumeAccountRateLimitResetCreditResponse { outcome }.into(),
        ))
    }

    async fn rate_limit_reset_backend_client(&self) -> Result<BackendClient, JSONRPCErrorError> {
        let config = self.current_config().await?;
        let Some(auth) = self.auth_manager.auth().await else {
            return Err(invalid_request(
                "codex account authentication required for rate limit reset credits",
            ));
        };

        Ok(self.backend_client_for_auth(&auth, &config))
    }
}

/// A server error or a broken connection says nothing about the credit. Nothing was sent if
/// the sign-in failed here.
fn was_refused(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<BackendRequestError>() {
        Some(BackendRequestError::UnexpectedStatus { status, .. }) => status.is_client_error(),
        Some(BackendRequestError::LocalAuth(_)) => true,
        _ => false,
    }
}

fn rate_limit_reset_credits_from_backend(    details: BackendRateLimitResetCreditsDetails,
) -> Result<RateLimitResetCreditsSummary, String> {
    if details.available_count < 0 {
        return Err("negative available reset credit count".to_owned());
    }
    let credits = details
        .credits
        .into_iter()
        .map(rate_limit_reset_credit_from_backend)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RateLimitResetCreditsSummary {
        available_count: details.available_count,
        credits: Some(credits),
    })
}

fn rate_limit_reset_credit_from_backend(
    credit: BackendRateLimitResetCreditDetails,
) -> Result<RateLimitResetCredit, String> {
    let reset_type = match credit.reset_type.as_str() {
        "codex_rate_limits" => RateLimitResetType::CodexRateLimits,
        _ => RateLimitResetType::Unknown,
    };
    let status = match credit.status.as_str() {
        "available" => RateLimitResetCreditStatus::Available,
        "redeeming" => RateLimitResetCreditStatus::Redeeming,
        "redeemed" => RateLimitResetCreditStatus::Redeemed,
        _ => RateLimitResetCreditStatus::Unknown,
    };
    let granted_at = rate_limit_reset_credit_timestamp(&credit.granted_at)
        .map_err(|err| format!("invalid granted_at for credit `{}`: {err}", credit.id))?;
    let expires_at = credit
        .expires_at
        .as_deref()
        .map(rate_limit_reset_credit_timestamp)
        .transpose()
        .map_err(|err| format!("invalid expires_at for credit `{}`: {err}", credit.id))?;

    Ok(RateLimitResetCredit {
        id: credit.id,
        reset_type,
        status,
        granted_at,
        expires_at,
        title: credit.title,
        description: credit.description,
    })
}

fn rate_limit_reset_credit_timestamp(timestamp: &str) -> Result<i64, String> {
    DateTime::parse_from_rfc3339(timestamp)
        .map(|timestamp| timestamp.timestamp())
        .map_err(|err| format!("failed to parse timestamp `{timestamp}`: {err}"))
}
