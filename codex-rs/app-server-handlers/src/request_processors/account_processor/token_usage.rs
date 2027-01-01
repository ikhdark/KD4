//! Owns reading the account's token usage profile.

use super::AccountRequestProcessor;
use super::super::AccountTokenUsageDailyBucket;
use super::super::AccountTokenUsageSummary;
use super::super::ClientResponsePayload;
use super::super::Duration;
use super::super::GetAccountTokenUsageResponse;
use super::super::JSONRPCErrorError;
use super::super::Result;
use super::super::TokenUsageProfile;
use super::super::internal_error;
use super::super::invalid_request;

const ACCOUNT_TOKEN_USAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 10);

impl AccountRequestProcessor {
    pub(crate) async fn get_account_token_usage(
        &self,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.get_account_token_usage_response()
            .await
            .map(|response| Some(response.into()))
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

    fn account_token_usage_response(
        profile: TokenUsageProfile,
    ) -> Result<GetAccountTokenUsageResponse, JSONRPCErrorError> {
        if profile.metadata.as_ref().is_some_and(codex_backend_client::ProfileMetadata::has_stats_error) {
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
}
