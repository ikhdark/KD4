//! Owns asking the workspace owner for more credits.

use super::ACCOUNT_BACKEND_REQUEST_TIMEOUT;
use super::AccountRequestProcessor;
use super::super::AddCreditsNudgeCreditType;
use super::super::AddCreditsNudgeEmailStatus;
use super::super::BackendAddCreditsNudgeCreditType;
use super::super::ClientResponsePayload;
use super::super::JSONRPCErrorError;
use super::super::Result;
use super::super::SendAddCreditsNudgeEmailParams;
use super::super::SendAddCreditsNudgeEmailResponse;
use super::super::internal_error;
use super::super::invalid_request;

impl AccountRequestProcessor {
    pub(crate) async fn send_add_credits_nudge_email(
        &self,
        params: SendAddCreditsNudgeEmailParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.send_add_credits_nudge_email_response(params)
            .await
            .map(|response| Some(response.into()))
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
