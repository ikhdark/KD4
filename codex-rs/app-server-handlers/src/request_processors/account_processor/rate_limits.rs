//! Owns reading the account's rate limits.

use super::ACCOUNT_BACKEND_REQUEST_TIMEOUT;
use super::AccountRequestProcessor;
use super::super::ClientResponsePayload;
use super::super::GetAccountRateLimitsResponse;
use super::super::HashMap;
use super::super::JSONRPCErrorError;
use super::super::RateLimitResetCreditsSummary;
use super::super::Result;
use super::super::internal_error;
use super::super::invalid_request;

impl AccountRequestProcessor {
    pub(crate) async fn get_account_rate_limits(
        &self,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.read_account(async |_| self.get_account_rate_limits_response().await)
            .await
            .map(|response| Some(response.into()))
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
            // The first explicit default replaces a bucket sent without an ID, but an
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
}
